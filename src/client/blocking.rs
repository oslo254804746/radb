use crate::beans::command::AdbCommand;
use crate::beans::{
    parse_file_info, AppInfo, DeviceLong, DeviceShort, DeviceState, FileInfo, ForwardItem,
    NetworkEndpoint, NetworkType, ReverseItem,
};
use crate::client::adb_client::DEFAULT_ADB_ADDR;
use crate::client::common::{
    self, build_forward_command, build_forward_remove_all_command, build_forward_remove_command,
    build_reverse_command, build_reverse_list_command, build_reverse_remove_all_command,
    build_reverse_remove_command, build_uninstall_command, command_output_to_result,
    extract_forward_item_from_output, extract_ip_from_output, extract_port_from_tcp_spec,
    extract_reverse_item_from_output, DeviceTextCommand,
};
use crate::errors::{AdbError, AdbResult};
use crate::progress::{LocalProgressCallback, TransferProgress};
use crate::protocols::blocking::AdbProtocol;
use crate::protocols::shell_v2::{BlockingShellV2Session, ShellV2Output};
use crate::sync_protocol::{self, RecvFrame};
use crate::utils::{adb_path, get_free_port};
use log::{debug, error};
use std::collections::HashMap;
use std::fmt::{Debug, Display};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub type ShellV2Session = BlockingShellV2Session;

/// Enable `TCP_NODELAY` on a fresh ADB connection. Deliberately does NOT
/// set socket read/write timeouts: long-lived streams (shell_v2, logcat,
/// shell/exec streams, forwarded connections) and slow commands
/// (`pm install` of a large APK can stay silent for over 30s) rely on a
/// no-idle-timeout contract. Transfer stalls are bounded only opt-in via
/// `transfer_io_timeout`, scoped to sync push/pull connections.
fn set_nodelay(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
}

/// Synchronous ADB server client that stores [`SocketAddr`] and establishes a
/// fresh TCP connection per request.

#[derive(Debug, Clone)]
pub struct AdbClient {
    addr: SocketAddr,
    connect_timeout: Option<Duration>,
    transfer_io_timeout: Option<Duration>,
}

impl Default for AdbClient {
    fn default() -> Self {
        Self::new(DEFAULT_ADB_ADDR)
    }
}

impl AdbClient {
    /// Create a blocking client targeting `addr` without performing network I/O.
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            connect_timeout: None,
            transfer_io_timeout: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn connect_timeout(&self) -> Option<Duration> {
        self.connect_timeout
    }

    /// Opt-in idle timeout applied only to sync push/pull connections of
    /// devices created from this client (default `None` = no timeout).
    /// See [`AdbDevice::with_transfer_io_timeout`].
    pub fn with_transfer_io_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.transfer_io_timeout = timeout;
        self
    }

    pub fn transfer_io_timeout(&self) -> Option<Duration> {
        self.transfer_io_timeout
    }

    /// Resolve `addr` into a `SocketAddr` without opening a probe TCP connection.
    pub fn from_addr<A: ToSocketAddrs>(addr: A) -> AdbResult<Self> {
        let resolved = addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| AdbError::connection_failed("Failed to resolve ADB server address"))?;
        Ok(Self::new(resolved))
    }

    /// Connect to an ADB server address to verify reachability, storing the resolved [`SocketAddr`].
    pub fn connect<A: ToSocketAddrs>(addr: A) -> AdbResult<Self> {
        let stream = TcpStream::connect(addr)?;
        let peer_addr = stream.peer_addr()?;
        drop(stream);
        Ok(Self::new(peer_addr))
    }

    pub fn connect_with_timeout<A: ToSocketAddrs>(addr: A, timeout: Duration) -> AdbResult<Self> {
        let mut last_err = None;
        for sock_addr in addr.to_socket_addrs()? {
            match TcpStream::connect_timeout(&sock_addr, timeout) {
                Ok(stream) => {
                    let peer_addr = stream.peer_addr()?;
                    drop(stream);
                    return Ok(Self::new(peer_addr).with_timeout(timeout));
                }
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err
            .map(AdbError::from)
            .unwrap_or_else(|| AdbError::connection_failed("Failed to resolve ADB server address")))
    }

    fn open_stream(&self) -> AdbResult<TcpStream> {
        let stream = if let Some(timeout) = self.connect_timeout {
            TcpStream::connect_timeout(&self.addr, timeout)?
        } else {
            TcpStream::connect(self.addr)?
        };
        set_nodelay(&stream);
        Ok(stream)
    }

    pub fn device<S: Into<String>>(&self, serial: S) -> AdbDevice {
        let mut device = AdbDevice::new(serial, self.addr);
        device.connect_timeout = self.connect_timeout;
        device.transfer_io_timeout = self.transfer_io_timeout;
        device
    }

    pub fn device_by_transport_id(&self, transport_id: u64) -> AdbDevice {
        let mut device = AdbDevice::with_transport_id(transport_id, self.addr);
        device.connect_timeout = self.connect_timeout;
        device.transfer_io_timeout = self.transfer_io_timeout;
        device
    }

    pub fn device_from_short(&self, info: &DeviceShort) -> AdbDevice {
        let mut device = AdbDevice::from_device_short(info, self.addr);
        device.connect_timeout = self.connect_timeout;
        device.transfer_io_timeout = self.transfer_io_timeout;
        device
    }

    pub fn device_from_long(&self, info: &DeviceLong) -> AdbDevice {
        let mut device = AdbDevice::from_device_long(info, self.addr);
        device.connect_timeout = self.connect_timeout;
        device.transfer_io_timeout = self.transfer_io_timeout;
        device
    }

    pub fn parse_device_list_lines<T>(lines: &str, addr: T) -> AdbResult<Vec<AdbDevice<T>>>
    where
        T: ToSocketAddrs + Clone + Debug,
    {
        Ok(common::parse_device_short_list(lines)
            .into_iter()
            .map(|entry| AdbDevice::from_device_short(&entry, addr.clone()))
            .collect())
    }

    pub fn server_version(&self) -> AdbResult<String> {
        let mut stream = self.open_stream()?;
        stream.send_cmd_then_check_okay("host:version")?;
        let version_string = stream.read_response()?;
        let version = usize::from_str_radix(version_string.trim(), 16)?;
        Ok(version.to_string())
    }

    pub fn server_kill(&self) -> AdbResult<()> {
        let mut stream = self.open_stream()?;
        stream.send_cmd_then_check_okay("host:kill")?;
        Ok(())
    }

    pub fn connect_device(&self, serial: &str) -> AdbResult<String> {
        if serial.is_empty() {
            return Err(AdbError::protocol_error("serial must not be empty"));
        }
        let mut stream = self.open_stream()?;
        let command = format!("host:connect:{}", serial);
        stream.send_cmd_then_check_okay(&command)?;
        stream.read_response()
    }

    pub fn disconnect_device(&self, serial: &str) -> AdbResult<String> {
        if serial.is_empty() {
            return Err(AdbError::protocol_error("serial must not be empty"));
        }
        let mut stream = self.open_stream()?;
        let command = format!("host:disconnect:{}", serial);
        stream.send_cmd_then_check_okay(&command)?;
        stream.read_response()
    }

    pub fn devices(&self) -> AdbResult<Vec<DeviceShort>> {
        let mut stream = self.open_stream()?;
        stream.send_cmd_then_check_okay("host:devices")?;
        let resp = stream.read_response()?;
        Ok(common::parse_device_short_list(&resp))
    }

    pub fn devices_long(&self) -> AdbResult<Vec<DeviceLong>> {
        let mut stream = self.open_stream()?;
        stream.send_cmd_then_check_okay("host:devices-l")?;
        let resp = stream.read_response()?;
        Ok(common::parse_device_long_list(&resp))
    }

    pub fn list_devices(&self) -> AdbResult<Vec<AdbDevice>> {
        let devices = self.devices()?;
        Ok(devices
            .iter()
            .map(|entry| self.device_from_short(entry))
            .collect())
    }

    pub fn list_devices_long(&self) -> AdbResult<Vec<AdbDevice>> {
        let devices = self.devices_long()?;
        Ok(devices
            .iter()
            .map(|entry| self.device_from_long(entry))
            .collect())
    }

    pub fn iter_devices(&self) -> AdbResult<impl Iterator<Item = AdbDevice>> {
        Ok(self.list_devices()?.into_iter())
    }

    pub fn forward_list(&self) -> AdbResult<Vec<ForwardItem>> {
        let mut stream = self.open_stream()?;
        stream.send_cmd_then_check_okay("host:list-forward")?;
        let resp = stream.read_response()?;
        Ok(common::extract_forward_item_from_output(&resp))
    }
}

pub struct LogcatIterator {
    reader: BufReader<TcpStream>,
    buffer: String,
}

impl Iterator for LogcatIterator {
    type Item = Result<String, std::io::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.buffer.clear();
        match self.reader.read_line(&mut self.buffer) {
            Ok(0) => None,
            Ok(_) => Some(Ok(self.buffer.clone())),
            Err(e) => Some(Err(e)),
        }
    }
}

/// Synchronous ADB device handle (requires feature `blocking`).
#[derive(Debug, Clone)]
pub struct AdbDevice<T = SocketAddr>
where
    T: ToSocketAddrs + Clone + Debug,
{
    pub serial: Option<String>,
    pub transport_id: Option<u64>,
    pub state: Option<DeviceState>,
    pub properties: HashMap<String, String>,
    pub addr: T,
    pub connect_timeout: Option<Duration>,
    /// Opt-in idle timeout for sync push/pull connections only.
    /// `None` (default) means no read/write timeout.
    pub transfer_io_timeout: Option<Duration>,
}

impl<T> AdbDevice<T>
where
    T: ToSocketAddrs + Clone + Debug,
{
    pub fn new<U: Into<String>>(serial: U, addr: T) -> Self {
        Self {
            serial: Some(serial.into()),
            transport_id: None,
            state: None,
            properties: HashMap::new(),
            addr,
            connect_timeout: None,
            transfer_io_timeout: None,
        }
    }

    pub fn with_transport_id(transport_id: u64, addr: T) -> Self {
        Self {
            serial: None,
            transport_id: Some(transport_id),
            state: None,
            properties: HashMap::new(),
            addr,
            connect_timeout: None,
            transfer_io_timeout: None,
        }
    }

    pub fn with_state(mut self, state: DeviceState) -> Self {
        self.state = Some(state);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// Set an opt-in idle timeout scoped to sync push/pull connections
    /// (including the pull `STAT` lookup). When set, a transfer whose
    /// socket stays idle longer than `timeout` fails instead of hanging
    /// while holding the local file open. It never applies to shell,
    /// logcat, exec, or forwarded streams, which keep their
    /// no-idle-timeout contract. Default `None` = no timeout.
    pub fn with_transfer_io_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.transfer_io_timeout = timeout;
        self
    }

    pub fn from_device_short(info: &DeviceShort, addr: T) -> Self {
        Self {
            serial: Some(info.serial.clone()),
            transport_id: None,
            state: Some(info.state.clone()),
            properties: HashMap::new(),
            addr,
            connect_timeout: None,
            transfer_io_timeout: None,
        }
    }

    pub fn from_device_long(info: &DeviceLong, addr: T) -> Self {
        let mut properties = HashMap::new();
        if let Some(ref usb) = info.usb {
            properties.insert("usb".to_string(), usb.clone());
        }
        if let Some(ref product) = info.product {
            properties.insert("product".to_string(), product.clone());
        }
        if let Some(ref model) = info.model {
            properties.insert("model".to_string(), model.clone());
        }
        if let Some(ref device) = info.device {
            properties.insert("device".to_string(), device.clone());
        }
        Self {
            serial: Some(info.serial.clone()),
            transport_id: info.transport_id,
            state: Some(info.state.clone()),
            properties,
            addr,
            connect_timeout: None,
            transfer_io_timeout: None,
        }
    }

    pub fn get_open_transport_prefix(&self, command: Option<&str>) -> AdbResult<String> {
        common::build_transport_prefix(self.serial.as_deref(), self.transport_id, command)
    }

    pub fn list2cmdline(args: &[&str]) -> String {
        args.iter()
            .map(|&arg| common::escape_shell_arg(arg))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn connect_raw(&self) -> AdbResult<TcpStream> {
        if let Some(timeout) = self.connect_timeout {
            let mut last_err = None;
            for sock_addr in self.addr.to_socket_addrs()? {
                match TcpStream::connect_timeout(&sock_addr, timeout) {
                    Ok(stream) => {
                        set_nodelay(&stream);
                        return Ok(stream);
                    }
                    Err(err) => last_err = Some(err),
                }
            }
            Err(last_err.map(AdbError::from).unwrap_or_else(|| {
                AdbError::connection_failed("Failed to resolve ADB server address")
            }))
        } else {
            let stream = TcpStream::connect(&self.addr)?;
            set_nodelay(&stream);
            Ok(stream)
        }
    }

    pub fn open_transport(&self, command: Option<&str>) -> AdbResult<TcpStream> {
        let prefix = self.get_open_transport_prefix(command)?;
        let mut stream = self.connect_raw()?;
        stream.send_cmd_then_check_okay(&prefix)?;
        Ok(stream)
    }

    fn get_with_command(&self, command: &str) -> AdbResult<String> {
        let mut conn = self.open_transport(Some(command))?;
        conn.read_response()
    }

    fn run_text_command(&self, command: DeviceTextCommand) -> AdbResult<String> {
        if let Some(cmd) = command.transport_command() {
            self.get_with_command(cmd)
        } else if let Some(args) = command.shell_args() {
            let out = self.shell(args)?;
            if command.trim_output() {
                Ok(out.trim().to_string())
            } else {
                Ok(out)
            }
        } else {
            Err(AdbError::protocol_error(format!(
                "Unsupported text command: {:?}",
                command
            )))
        }
    }

    pub fn get_state(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::State)
    }

    pub fn get_serialno(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::SerialNo)
    }

    pub fn get_devpath(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::DevPath)
    }

    pub fn get_features(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::Features)
    }

    pub fn shell_stream<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<TcpStream> {
        let mut conn = self.open_transport(None)?;
        let cmd = command.into().get_command();
        let send_cmd = format!("shell:{}", cmd);
        conn.send_cmd_then_check_okay(&send_cmd)?;
        Ok(conn)
    }

    pub fn shell<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<String> {
        let mut s = self.shell_stream(command)?;
        s.read_until_close()
    }

    pub fn shell_trim<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<String> {
        let output = self.shell(command)?;
        Ok(output.trim().to_string())
    }

    pub fn exec_stream<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<TcpStream> {
        let mut conn = self.open_transport(None)?;
        let cmd = command.into().get_command();
        let send_cmd = format!("exec:{}", cmd);
        conn.send_cmd_then_check_okay(&send_cmd)?;
        Ok(conn)
    }

    pub fn exec_bytes<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<Vec<u8>> {
        let mut stream = self.exec_stream(command)?;
        stream.read_bytes_until_close()
    }

    pub fn shell_v2_session<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<ShellV2Session> {
        let mut conn = self.open_transport(None)?;
        let cmd = command.into().get_command();
        let send_cmd = format!("shell,v2,raw:{}", cmd);
        conn.send_cmd_then_check_okay(&send_cmd)?;
        Ok(ShellV2Session::new(conn))
    }

    pub fn shell_v2<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<ShellV2Output> {
        self.shell_v2_session(command)?.wait_with_output()
    }

    pub fn shell_v2_output<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<ShellV2Output> {
        self.shell_v2(command)
    }

    pub fn forward(&self, local: &str, remote: &str, norebind: bool) -> AdbResult<()> {
        let full_cmd = build_forward_command(local, remote, norebind);
        let mut connection = self.open_transport(Some(&full_cmd))?;
        connection.check_optional_second_okay(&full_cmd)?;
        Ok(())
    }

    pub fn forward_list(&self) -> AdbResult<Vec<ForwardItem>> {
        let mut connection = self.open_transport(Some("list-forward"))?;
        let content = connection.read_response()?;
        Ok(extract_forward_item_from_output(&content))
    }

    pub fn forward_remove(&self, local: &str) -> AdbResult<()> {
        if local.is_empty() {
            return Err(AdbError::protocol_error(
                "forward_remove local spec must not be empty",
            ));
        }
        let full_cmd = build_forward_remove_command(local);
        let mut connection = self.open_transport(Some(&full_cmd))?;
        connection.check_optional_second_okay(&full_cmd)?;
        Ok(())
    }

    pub fn forward_remove_all(&self) -> AdbResult<()> {
        let cmd = build_forward_remove_all_command();
        let mut connection = self.open_transport(Some(cmd))?;
        connection.check_optional_second_okay(cmd)?;
        Ok(())
    }

    pub fn forward_remote_port(&self, remote: u16) -> AdbResult<u16> {
        let remote = format!("tcp:{}", remote);

        if let Ok(existing_forwards) = self.forward_list() {
            for item in existing_forwards {
                if let Some(ref serial) = self.serial {
                    if item.serial == *serial && item.remote == remote {
                        if let Some(local_port) = extract_port_from_tcp_spec(&item.local) {
                            debug!("Found existing forward: {} -> {}", item.local, item.remote);
                            return Ok(local_port);
                        }
                    }
                }
            }
        }
        let local_port = get_free_port()?;
        let local = format!("tcp:{}", local_port);
        self.forward(&local, &remote, false)?;
        Ok(local_port)
    }

    pub fn reverse(&self, remote: &str, local: &str, norebind: bool) -> AdbResult<()> {
        let full_cmd = build_reverse_command(remote, local, norebind);
        let mut connection = self.open_transport(None)?;
        connection.send_cmd_then_check_okay(&full_cmd)?;
        connection.check_optional_second_okay(&full_cmd)?;
        Ok(())
    }

    pub fn reverse_list(&self) -> AdbResult<Vec<ReverseItem>> {
        let cmd = build_reverse_list_command();
        let mut connection = self.open_transport(None)?;
        connection.send_cmd_then_check_okay(cmd)?;
        let content = connection.read_reverse_response(cmd)?;
        Ok(extract_reverse_item_from_output(&content))
    }

    pub fn reverse_remove(&self, remote: &str) -> AdbResult<()> {
        if remote.is_empty() {
            return Err(AdbError::protocol_error(
                "reverse_remove remote spec must not be empty",
            ));
        }
        let cmd = build_reverse_remove_command(remote);
        let mut connection = self.open_transport(None)?;
        connection.send_cmd_then_check_okay(&cmd)?;
        connection.check_optional_second_okay(&cmd)?;
        Ok(())
    }

    pub fn reverse_remove_all(&self) -> AdbResult<()> {
        let cmd = build_reverse_remove_all_command();
        let mut connection = self.open_transport(None)?;
        connection.send_cmd_then_check_okay(cmd)?;
        connection.check_optional_second_okay(cmd)?;
        Ok(())
    }

    pub fn create_connection(&self, endpoint: NetworkEndpoint) -> AdbResult<TcpStream> {
        let service = endpoint.to_adb_service()?;
        let mut connection = self.open_transport(None)?;
        connection.send_cmd_then_check_okay(&service)?;
        Ok(connection)
    }

    pub fn create_connection_with_type<S: Display>(
        &self,
        network_type: NetworkType,
        address: S,
    ) -> AdbResult<TcpStream> {
        let endpoint = NetworkEndpoint::from_network_type(network_type, address)?;
        self.create_connection(endpoint)
    }

    pub fn adb_output(&self, command: &[&str]) -> AdbResult<String> {
        let adb_ = adb_path()?;
        if !adb_.exists() {
            return Err(AdbError::from_display("adb not found"));
        }
        let serial = self
            .serial
            .as_deref()
            .ok_or_else(|| AdbError::protocol_error("device serial is required for adb_output"))?;
        let mut cmd = std::process::Command::new(adb_);
        cmd.arg("-s").arg(serial).args(command);
        debug!("Executing adb command: {:?}", cmd);
        let output = cmd.output()?;
        command_output_to_result(command, output)
    }

    pub fn tcpip(&self, port: u16) -> AdbResult<String> {
        let mut connection = self.open_transport(None)?;
        let cmd = format!("tcpip:{}", port);
        connection.send_cmd_then_check_okay(&cmd)?;
        connection.read_until_close()
    }

    /// Apply the opt-in transfer idle timeout to one sync push/pull
    /// connection. No-op when `transfer_io_timeout` is `None`.
    fn apply_transfer_io_timeout(&self, conn: &TcpStream) {
        if let Some(timeout) = self.transfer_io_timeout {
            let _ = conn.set_read_timeout(Some(timeout));
            let _ = conn.set_write_timeout(Some(timeout));
        }
    }

    /// Push a local file to `remote` using native ADB `sync:SEND` (zero `adb` subprocess).
    pub fn push(&self, local: impl AsRef<Path>, remote: &str) -> AdbResult<()> {
        self.push_with_mode(local, remote, sync_protocol::DEFAULT_PUSH_MODE)?;
        Ok(())
    }

    /// Like [`Self::push`], reporting byte progress (total = local file
    /// size for regular files, `None` otherwise). The callback returning
    /// `false` cancels the transfer with [`AdbError::Cancelled`].
    ///
    /// Unlike [`Self::push`] (`AdbResult<()>`), this returns
    /// `AdbResult<usize>` with the bytes transferred. The initial
    /// `transferred == 0` callback runs before the `SEND` frame is
    /// written, so cancelling there does not create or truncate the
    /// remote file; cancelling mid-transfer may leave a partial remote
    /// file. The final (100%) callback fires after the last `DATA` chunk
    /// is written, before the `DONE` frame and the peer's `OKAY`
    /// acknowledgement, so it does not by itself prove the push landed.
    pub fn push_with_progress(
        &self,
        local: impl AsRef<Path>,
        remote: &str,
        progress: impl FnMut(TransferProgress) -> bool,
    ) -> AdbResult<usize> {
        self.push_with_mode_and_progress(
            local,
            remote,
            sync_protocol::DEFAULT_PUSH_MODE,
            Some(progress),
        )
    }

    pub fn push_with_mode(
        &self,
        local: impl AsRef<Path>,
        remote: &str,
        mode: u32,
    ) -> AdbResult<usize> {
        self.push_with_mode_and_progress(local, remote, mode, None::<fn(TransferProgress) -> bool>)
    }

    /// Push a local file with an explicit mode and optional progress
    /// callback; see [`Self::push_with_progress`] for callback semantics.
    pub fn push_with_mode_and_progress(
        &self,
        local: impl AsRef<Path>,
        remote: &str,
        mode: u32,
        progress: Option<impl FnMut(TransferProgress) -> bool>,
    ) -> AdbResult<usize> {
        let local_path = local.as_ref();
        let mut file = File::open(local_path)?;
        let metadata = file.metadata().ok();
        // Only regular files have a meaningful total; special files
        // (FIFO/device) report len 0 or garbage.
        let total = metadata
            .as_ref()
            .filter(|meta| meta.is_file())
            .map(|meta| meta.len());
        let mtime = metadata
            .and_then(|meta| meta.modified().ok())
            .map(sync_protocol::system_time_to_u32)
            .unwrap_or_else(sync_protocol::current_unix_timestamp_u32);
        let mut progress = progress;
        let progress: Option<LocalProgressCallback<'_>> = match progress.as_mut() {
            Some(callback) => Some(callback),
            None => None,
        };
        let written = self.push_reader_inner(&mut file, remote, mode, mtime, total, progress)?;
        debug!(
            "sync SEND {:?} -> {} ({} bytes, mode {:o})",
            local_path,
            remote,
            written,
            sync_protocol::normalize_file_mode(mode)
        );
        Ok(written)
    }

    pub fn push_reader<R: Read>(&self, reader: R, remote: &str, mode: u32) -> AdbResult<usize> {
        let mtime = sync_protocol::current_unix_timestamp_u32();
        self.push_reader_with_mtime(reader, remote, mode, mtime)
    }

    pub fn push_reader_with_mtime<R: Read>(
        &self,
        reader: R,
        remote: &str,
        mode: u32,
        mtime: u32,
    ) -> AdbResult<usize> {
        self.push_reader_inner(reader, remote, mode, mtime, None, None)
    }

    /// Like [`Self::push_reader`], reporting byte progress. Pass the
    /// expected byte count as `total` when known; the callback returning
    /// `false` cancels the transfer. See [`Self::push_with_progress`] for
    /// cancel/partial-file semantics.
    pub fn push_reader_with_progress<R: Read>(
        &self,
        reader: R,
        remote: &str,
        mode: u32,
        total: Option<u64>,
        mut progress: impl FnMut(TransferProgress) -> bool,
    ) -> AdbResult<usize> {
        let mtime = sync_protocol::current_unix_timestamp_u32();
        self.push_reader_inner(reader, remote, mode, mtime, total, Some(&mut progress))
    }

    fn push_reader_inner<R: Read>(
        &self,
        mut reader: R,
        remote: &str,
        mode: u32,
        mtime: u32,
        total: Option<u64>,
        progress: Option<LocalProgressCallback<'_>>,
    ) -> AdbResult<usize> {
        let mut conn = self.open_transport(None)?;
        self.apply_transfer_io_timeout(&conn);
        conn.send_cmd_then_check_okay("sync:")?;
        sync_protocol::write_send_stream_blocking_with_progress(
            &mut conn,
            &mut reader,
            remote,
            mode,
            mtime,
            total,
            progress,
        )
    }

    pub fn pull(&self, src: &str, dest: impl AsRef<Path>) -> AdbResult<usize> {
        self.pull_inner(src, dest, None)
    }

    /// Like [`Self::pull`], reporting byte progress. The total comes from
    /// a `sync:STAT` lookup before the transfer: only regular files yield
    /// a total (symlinks/directories/devices and failed lookups give
    /// `None`); note the v1 `STAT` size is 32-bit, so files of 4 GiB or
    /// more report a truncated total. The callback returning `false`
    /// cancels: at `transferred == 0` no local file is created,
    /// mid-transfer the partial file is left in place.
    pub fn pull_with_progress(
        &self,
        src: &str,
        dest: impl AsRef<Path>,
        mut progress: impl FnMut(TransferProgress) -> bool,
    ) -> AdbResult<usize> {
        self.pull_inner(src, dest, Some(&mut progress))
    }

    fn pull_inner(
        &self,
        src: &str,
        dest: impl AsRef<Path>,
        mut progress: Option<LocalProgressCallback<'_>>,
    ) -> AdbResult<usize> {
        let total = match &progress {
            Some(_) => self
                .stat_inner(src, true)
                .ok()
                .and_then(|info| sync_protocol::regular_file_stat_total(info.mode, info.size)),
            None => None,
        };
        if let Some(callback) = progress.as_deref_mut() {
            if !callback(TransferProgress::new(0, total)) {
                return Err(AdbError::cancelled(0));
            }
        }
        let mut size = 0;
        let mut file = File::create(dest.as_ref())?;
        for content in self.iter_content_inner(src, true)? {
            let chunk = content?;
            file.write_all(&chunk)?;
            size += chunk.len();
            if let Some(callback) = progress.as_deref_mut() {
                if !callback(TransferProgress::new(size as u64, total)) {
                    let _ = file.flush();
                    return Err(AdbError::cancelled(size as u64));
                }
            }
        }
        file.flush()?;
        Ok(size)
    }

    pub fn iter_directory(
        &self,
        path: &str,
    ) -> AdbResult<impl Iterator<Item = AdbResult<FileInfo>>> {
        let mut conn = self.prepare_sync(path, "LIST")?;
        let mut done = false;
        Ok(std::iter::from_fn(move || {
            if done {
                return None;
            }
            let id = match conn.recv_exact(4) {
                Ok(data) => data,
                Err(err) => {
                    done = true;
                    return Some(Err(err));
                }
            };
            if id.as_slice() == sync_protocol::ID_DONE {
                done = true;
                None
            } else if id.as_slice() == sync_protocol::ID_DENT {
                let current_data = match conn.recv_exact(16) {
                    Ok(data) => data,
                    Err(err) => {
                        done = true;
                        return Some(Err(err));
                    }
                };
                let name_length = match sync_protocol::parse_u32_le(&current_data[12..16]) {
                    Ok(len) => len as usize,
                    Err(err) => {
                        done = true;
                        return Some(Err(err));
                    }
                };
                let entry_path = match conn.read_string(name_length) {
                    Ok(path) => path,
                    Err(err) => {
                        done = true;
                        return Some(Err(err));
                    }
                };
                Some(parse_file_info(current_data, entry_path).map_err(AdbError::from))
            } else if id.as_slice() == sync_protocol::ID_FAIL {
                done = true;
                let reason = conn
                    .recv_exact(4)
                    .and_then(|b| sync_protocol::parse_u32_le(&b))
                    .and_then(|len| conn.read_string(len as usize))
                    .unwrap_or_default();
                Some(Err(AdbError::protocol_error(format!(
                    "sync LIST failed: {}",
                    reason
                ))))
            } else {
                done = true;
                Some(Err(AdbError::protocol_error(format!(
                    "Unexpected sync LIST frame id: {}",
                    String::from_utf8_lossy(&id)
                ))))
            }
        }))
    }

    pub fn exists(&self, path: &str) -> AdbResult<bool> {
        let file_info = self.stat(path)?;
        Ok(file_info.mode != 0 || file_info.mtime != 0)
    }

    pub fn stat(&self, path: &str) -> AdbResult<FileInfo> {
        self.stat_inner(path, false)
    }

    fn stat_inner(&self, path: &str, transfer: bool) -> AdbResult<FileInfo> {
        let mut conn = self.prepare_sync_inner(path, "STAT", transfer)?;
        let id = conn.recv_exact(4)?;
        if id.as_slice() == sync_protocol::ID_STAT {
            let current_data = conn.recv_exact(12)?;
            return Ok(parse_file_info(current_data, path)?);
        }
        if id.as_slice() == sync_protocol::ID_FAIL {
            let len_bytes = conn.recv_exact(4)?;
            let len = sync_protocol::parse_u32_le(&len_bytes)? as usize;
            let reason = conn.read_string(len)?;
            return Err(AdbError::protocol_error(format!(
                "sync STAT '{}' failed: {}",
                path, reason
            )));
        }
        Err(AdbError::protocol_error(format!(
            "Unexpected sync STAT response: {}",
            String::from_utf8_lossy(&id)
        )))
    }

    pub fn list(&self, path: &str) -> AdbResult<Vec<FileInfo>> {
        self.iter_directory(path)?.collect()
    }

    pub fn read_text(&self, path: &str) -> AdbResult<String> {
        let chunks = self
            .iter_content(path)?
            .collect::<AdbResult<Vec<Vec<u8>>>>()?;
        let bytes = chunks.concat();
        Ok(String::from_utf8_lossy(&bytes).to_string())
    }

    pub fn prepare_sync(&self, path: &str, command: &str) -> AdbResult<TcpStream> {
        self.prepare_sync_inner(path, command, false)
    }

    fn prepare_sync_inner(
        &self,
        path: &str,
        command: &str,
        transfer: bool,
    ) -> AdbResult<TcpStream> {
        debug!("sync {:?} path={:?}", command, path);
        let mut conn = self.open_transport(None)?;
        if transfer {
            self.apply_transfer_io_timeout(&conn);
        }
        conn.send_cmd_then_check_okay("sync:")?;
        let command_id: [u8; 4] = command
            .as_bytes()
            .try_into()
            .map_err(|_| AdbError::protocol_error("sync command must be 4 bytes"))?;
        let total_byte = sync_protocol::encode_path_command(&command_id, path);
        conn.send_all(&total_byte)?;
        Ok(conn)
    }

    pub fn iter_content(&self, path: &str) -> AdbResult<impl Iterator<Item = AdbResult<Vec<u8>>>> {
        self.iter_content_inner(path, false)
    }

    fn iter_content_inner(
        &self,
        path: &str,
        transfer: bool,
    ) -> AdbResult<impl Iterator<Item = AdbResult<Vec<u8>>>> {
        let mut connection = self.prepare_sync_inner(path, "RECV", transfer)?;
        let mut done = false;
        Ok(std::iter::from_fn(move || {
            if done {
                return None;
            }
            match sync_protocol::read_recv_frame(&mut connection) {
                Ok(RecvFrame::Data(data)) => Some(Ok(data)),
                Ok(RecvFrame::Done) => {
                    done = true;
                    None
                }
                Ok(RecvFrame::Fail(message)) => {
                    done = true;
                    error!("sync RECV failed: {}", message);
                    Some(Err(AdbError::protocol_error(message)))
                }
                Err(e) => {
                    done = true;
                    Some(Err(e))
                }
            }
        }))
    }

    /// Capture a device screenshot as raw PNG bytes via `exec:screencap -p`,
    /// stripping any stderr noise outside the PNG chunk boundaries.
    pub fn screenshot(&self) -> AdbResult<Vec<u8>> {
        let raw = self.exec_bytes(["screencap", "-p"])?;
        Ok(common::sanitize_png_bytes(raw))
    }

    /// Capture a device screenshot and decode it into an [`image::RgbImage`]
    /// (requires optional feature `image`).
    #[cfg(feature = "image")]
    pub fn screenshot_image(&self) -> AdbResult<image::RgbImage> {
        let png_bytes = self.screenshot()?;
        let decoded = image::load_from_memory(&png_bytes).map_err(|err| {
            AdbError::parse_error(format!("Failed to decode screenshot PNG: {}", err))
        })?;
        Ok(decoded.into_rgb8())
    }

    pub fn keyevent(&self, keycode: &str) -> AdbResult<String> {
        self.shell(["input", "keyevent", keycode])
    }

    pub fn switch_screen(&self, status: bool) -> AdbResult<String> {
        if status {
            self.keyevent("224")
        } else {
            self.keyevent("223")
        }
    }

    pub fn install(&self, path_or_url: &str) -> AdbResult<()> {
        let dst = format!(
            "/data/local/tmp/tmp-{}.apk",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis()
        );

        if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
            #[cfg(feature = "http")]
            {
                let mut resp = reqwest::blocking::get(path_or_url).map_err(|err| {
                    AdbError::network_error(format!(
                        "Failed to download APK from {}: {}",
                        path_or_url, err
                    ))
                })?;
                if !resp.status().is_success() {
                    return Err(AdbError::network_error(format!(
                        "Failed to download APK from {}: HTTP {}",
                        path_or_url,
                        resp.status()
                    )));
                }
                let mut buffer = Vec::new();
                resp.read_to_end(&mut buffer)?;
                let mut cursor = std::io::Cursor::new(buffer);
                self.push_reader(&mut cursor, &dst, sync_protocol::DEFAULT_PUSH_MODE)?;
            }
            #[cfg(not(feature = "http"))]
            {
                return Err(AdbError::unsupported(
                    "Installing APK from HTTP/HTTPS URL requires enabling the `http` feature",
                ));
            }
        } else {
            debug!("Pushing APK {} -> {}", path_or_url, dst);
            self.push(path_or_url, &dst)?;
        }

        let resp = self.install_remote(&dst, true)?;
        debug!("Install APK succeeded: {}", resp.trim());
        Ok(())
    }

    pub fn install_remote(&self, path: &str, clean: bool) -> AdbResult<String> {
        let args = ["pm", "install", "-r", "-t", path];
        let output = self.shell(args)?;
        if !output.contains("Success") {
            return Err(AdbError::command_failed("pm install", output.trim()));
        }
        if clean {
            let _ = self.shell(["rm", path]);
        }
        Ok(output)
    }

    pub fn switch_airplane_mode(&self, status: bool) -> AdbResult<String> {
        let mut base_setting_cmd = vec!["settings", "put", "global", "airplane_mode_on"];
        let mut base_am_cmd = vec![
            "am",
            "broadcast",
            "-a",
            "android.intent.action.AIRPLANE_MODE",
            "--ez",
            "state",
        ];
        if status {
            base_setting_cmd.push("1");
            base_am_cmd.push("true");
        } else {
            base_setting_cmd.push("0");
            base_am_cmd.push("false");
        }
        self.shell(base_setting_cmd)?;
        self.shell(base_am_cmd)
    }

    pub fn switch_wifi(&self, status: bool) -> AdbResult<String> {
        let mut args = vec!["svc", "wifi"];
        if status {
            args.push("enable");
        } else {
            args.push("disable");
        }
        self.shell(args)
    }

    pub fn click(&self, x: i32, y: i32) -> AdbResult<String> {
        self.shell(["input", "tap", &x.to_string(), &y.to_string()])
    }

    pub fn swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, duration: i32) -> AdbResult<String> {
        self.shell([
            "input",
            "swipe",
            &x1.to_string(),
            &y1.to_string(),
            &x2.to_string(),
            &y2.to_string(),
            &duration.to_string(),
        ])
    }

    pub fn send_keys(&self, keys: &str) -> AdbResult<String> {
        self.shell(["input", "text", keys])
    }

    pub fn wlan_ip(&self) -> AdbResult<String> {
        let interface_commands = [
            ("wlan0", vec!["ip", "addr", "show", "dev", "wlan0"]),
            ("wlan0", vec!["ifconfig", "wlan0"]),
            ("eth0", vec!["ip", "addr", "show", "dev", "eth0"]),
            ("eth0", vec!["ifconfig", "eth0"]),
            ("", vec!["ip", "route", "get", "1.1.1.1"]),
        ];

        for (interface, cmd) in &interface_commands {
            if let Ok(result) = self.shell(cmd) {
                if let Some(ip) = extract_ip_from_output(&result) {
                    debug!("Found IP {} on interface {}", ip, interface);
                    return Ok(ip);
                }
            }
        }

        Err(AdbError::network_error(
            "Failed to retrieve WLAN IP from any interface",
        ))
    }

    pub fn uninstall(&self, package_name: &str) -> AdbResult<String> {
        self.shell(build_uninstall_command(package_name))
    }

    pub fn app_start(&self, package_name: &str) -> AdbResult<String> {
        self.shell(["am", "start", "-n", package_name])
    }

    pub fn app_stop(&self, package_name: &str) -> AdbResult<String> {
        self.shell(["am", "force-stop", package_name])
    }

    pub fn app_clear_data(&self, package_name: &str) -> AdbResult<String> {
        self.shell(["pm", "clear", package_name])
    }

    pub fn app_info(&self, package_name: &str) -> Option<AppInfo> {
        let output = self.shell(["pm", "list", "packages", package_name]).ok()?;
        if !output.contains(&format!("package:{}", package_name)) {
            return None;
        }
        let app_info_output = self.shell(["dumpsys", "package", package_name]).ok()?;
        Some(common::populate_app_info(package_name, &app_info_output))
    }

    pub fn if_screen_on(&self) -> AdbResult<bool> {
        let resp = self.shell(["dumpsys", "power"])?;
        Ok(resp.contains("mHoldingDisplaySuspendBlocker=true"))
    }

    pub fn remove(&self, path: &str) -> AdbResult<String> {
        self.shell_trim(["rm", path])
    }

    pub fn get_sdk_version(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::SdkVersion)
    }

    pub fn get_android_version(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::AndroidVersion)
    }

    pub fn get_device_model(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::DeviceModel)
    }

    pub fn get_device_brand(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::DeviceBrand)
    }

    pub fn get_device_manufacturer(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::DeviceManufacturer)
    }

    pub fn get_device_product(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::DeviceProduct)
    }

    pub fn get_device_abi(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::DeviceAbi)
    }

    pub fn get_device_gpu(&self) -> AdbResult<String> {
        let data = self.shell(["dumpsys", "SurfaceFlinger"])?;
        for line in data.lines() {
            if line.starts_with("GLES:") {
                return Ok(line.to_string());
            }
        }
        Err(AdbError::parse_error(
            "Failed to find GLES line in dumpsys SurfaceFlinger output",
        ))
    }

    pub fn logcat(
        &self,
        flush_exist: bool,
        command: Option<AdbCommand>,
    ) -> AdbResult<LogcatIterator> {
        if flush_exist {
            self.shell(["logcat", "-c"])?;
        }
        let conn = if let Some(command) = command {
            self.shell_stream(command)?
        } else {
            self.shell_stream(["logcat", "-v", "time"])?
        };
        Ok(LogcatIterator {
            reader: BufReader::new(conn),
            buffer: String::new(),
        })
    }
}
