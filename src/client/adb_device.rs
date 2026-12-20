use crate::beans::command::AdbCommand;
use crate::beans::{
    parse_file_info, AppInfo, DeviceLong, DeviceShort, DeviceState, FileInfo, ForwardItem,
    NetworkEndpoint, NetworkType, ReverseItem,
};
use crate::client::common::{
    self, build_forward_command, build_forward_remove_all_command, build_forward_remove_command,
    build_reverse_command, build_reverse_list_command, build_reverse_remove_all_command,
    build_reverse_remove_command, build_uninstall_command, command_output_to_result,
    extract_forward_item_from_output, extract_ip_from_output, extract_port_from_tcp_spec,
    extract_reverse_item_from_output, DeviceTextCommand,
};
use crate::errors::{AdbError, AdbResult};
use crate::progress::{ProgressCallback, TransferProgress};
use crate::protocols::shell_v2::{ShellV2Output, ShellV2Session};
use crate::protocols::tokio_async::AdbProtocol;
use crate::sync_protocol::{self, RecvFrame};
use crate::utils::adb_path;
use async_stream::stream;
use futures_core::Stream;
use futures_util::{pin_mut, StreamExt};
use log::{debug, error};
use std::collections::HashMap;
use std::fmt::{Debug, Display};
use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::fs::File as AsyncFile;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, ToSocketAddrs};
use tokio::process::Command;

/// Asynchronous ADB device handle.
///
/// Each operation opens a fresh connection to the ADB server and switches it to
/// this device's transport (`host:transport:<serial>` or `host:transport-id:<id>`),
/// allowing concurrent operations across shared `&AdbDevice` / `Arc<AdbDevice>` handles.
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
    /// Opt-in idle timeout for sync push/pull operations only.
    /// `None` (default) means no I/O timeout.
    pub transfer_io_timeout: Option<Duration>,
}

impl<T> AdbDevice<T>
where
    T: ToSocketAddrs + Clone + Debug,
{
    pub fn new<U>(serial: U, addr: T) -> Self
    where
        U: Into<String>,
    {
        AdbDevice {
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
        AdbDevice {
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

    /// Set an opt-in idle timeout scoped to sync push/pull operations
    /// (including the pull `STAT` lookup): each transfer I/O step that
    /// stays idle longer than `timeout` fails instead of hanging. It
    /// never applies to shell, logcat, exec, or forwarded streams, which
    /// keep their no-idle-timeout contract. Default `None` = no timeout.
    pub fn with_transfer_io_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.transfer_io_timeout = timeout;
        self
    }

    pub fn from_device_short(info: &DeviceShort, addr: T) -> Self {
        AdbDevice {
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
        AdbDevice {
            serial: Some(info.serial.clone()),
            transport_id: info.transport_id,
            state: Some(info.state.clone()),
            properties,
            addr,
            connect_timeout: None,
            transfer_io_timeout: None,
        }
    }

    /// Build the ADB host transport prefix (`host:transport:<serial>`,
    /// `host:transport-id:<id>`, `host-serial:<serial>:<cmd>`, or
    /// `host-transport-id:<id>:<cmd>`).
    pub fn get_open_transport_prefix(&self, command: Option<&str>) -> AdbResult<String> {
        common::build_transport_prefix(self.serial.as_deref(), self.transport_id, command)
    }

    pub fn list2cmdline(args: &[&str]) -> String {
        args.iter()
            .map(|&arg| common::escape_shell_arg(arg))
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub async fn open_transport(&self, command: Option<&str>) -> AdbResult<TcpStream> {
        let prefix = self.get_open_transport_prefix(command)?;
        let mut stream = if let Some(timeout) = self.connect_timeout {
            tokio::time::timeout(timeout, TcpStream::connect(self.addr.clone()))
                .await
                .map_err(|_| AdbError::timeout(timeout.as_secs().max(1)))??
        } else {
            TcpStream::connect(self.addr.clone()).await?
        };
        stream.send_cmd_then_check_okay(&prefix).await?;
        Ok(stream)
    }

    async fn get_with_command(&self, command: &str) -> AdbResult<String> {
        let mut conn = self.open_transport(Some(command)).await?;
        conn.read_response().await
    }

    async fn run_text_command(&self, command: DeviceTextCommand) -> AdbResult<String> {
        if let Some(cmd) = command.transport_command() {
            self.get_with_command(cmd).await
        } else if let Some(args) = command.shell_args() {
            let out = self.shell(args).await?;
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

    /// Equivalent to `adb get-state` (e.g. `"device"`).
    pub async fn get_state(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::State).await
    }

    /// Equivalent to `adb get-serialno`.
    pub async fn get_serialno(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::SerialNo).await
    }

    /// Equivalent to `adb get-devpath`.
    pub async fn get_devpath(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::DevPath).await
    }

    /// Equivalent to `adb features` (`features` host service).
    pub async fn get_features(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::Features).await
    }

    /// Open a legacy `shell:<cmd>` stream on the device.
    pub async fn shell_stream<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<TcpStream> {
        let mut conn = self.open_transport(None).await?;
        let cmd = command.into();
        let send_cmd = format!("shell:{}", cmd.get_command());
        conn.send_cmd_then_check_okay(&send_cmd).await?;
        Ok(conn)
    }

    /// Execute a legacy `shell:<cmd>` command and read its output until EOF.
    pub async fn shell<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<String> {
        let mut s = self.shell_stream(command).await?;
        s.read_until_close().await
    }

    pub async fn shell_trim<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<String> {
        let s = self.shell(command).await?;
        Ok(s.trim().to_string())
    }

    /// Open a raw binary `exec:<cmd>` stream without PTY `\r\n` mangling.
    ///
    /// Suitable for zero-disk binary streaming such as `screencap -p` or `perfetto`.
    pub async fn exec_stream<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<TcpStream> {
        let mut conn = self.open_transport(None).await?;
        let cmd = command.into();
        let send_cmd = format!("exec:{}", cmd.get_command());
        conn.send_cmd_then_check_okay(&send_cmd).await?;
        Ok(conn)
    }

    /// Execute an `exec:<cmd>` command and collect its exact raw binary output until EOF.
    pub async fn exec_bytes<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<Vec<u8>> {
        let mut stream = self.exec_stream(command).await?;
        stream.read_bytes_until_close().await
    }

    /// Open a timeout-free, long-lived ADB `shell,v2,raw:<cmd>` framed streaming session.
    ///
    /// Demultiplexes stdout (`id=1`), stderr (`id=2`), and exit code (`id=3`), while
    /// supporting stdin writes (`id=0`), close-stdin (`id=4`), and window resizes (`id=5`).
    pub async fn shell_v2_session<C: Into<AdbCommand>>(
        &self,
        command: C,
    ) -> AdbResult<ShellV2Session> {
        let mut conn = self.open_transport(None).await?;
        let cmd = command.into();
        let send_cmd = format!("shell,v2,raw:{}", cmd.get_command());
        conn.send_cmd_then_check_okay(&send_cmd).await?;
        Ok(ShellV2Session::new(conn))
    }

    /// Execute a one-shot ADB `shell,v2,raw:<cmd>` command and collect separated
    /// stdout, stderr, and exit code.
    pub async fn shell_v2<C: Into<AdbCommand>>(&self, command: C) -> AdbResult<ShellV2Output> {
        let session = self.shell_v2_session(command).await?;
        session.wait_with_output().await
    }

    /// Alias for [`Self::shell_v2`] returning [`ShellV2Output`].
    pub async fn shell_v2_output<C: Into<AdbCommand>>(
        &self,
        command: C,
    ) -> AdbResult<ShellV2Output> {
        self.shell_v2(command).await
    }

    /// Create a host-to-device port forward rule (`forward:<local>;<remote>`).
    pub async fn forward(&self, local: &str, remote: &str, norebind: bool) -> AdbResult<()> {
        let full_cmd = build_forward_command(local, remote, norebind);
        let mut connection = self.open_transport(Some(&full_cmd)).await?;
        connection.check_optional_second_okay(&full_cmd).await?;
        Ok(())
    }

    /// List host-to-device port forward rules (`list-forward`).
    pub async fn forward_list(&self) -> AdbResult<Vec<ForwardItem>> {
        let mut connection = self.open_transport(Some("list-forward")).await?;
        let content = connection.read_response().await?;
        Ok(extract_forward_item_from_output(&content))
    }

    /// Remove a specific host-to-device port forward rule (`killforward:<local>`).
    pub async fn forward_remove(&self, local: &str) -> AdbResult<()> {
        if local.is_empty() {
            return Err(AdbError::protocol_error(
                "forward_remove local spec must not be empty",
            ));
        }
        let full_cmd = build_forward_remove_command(local);
        let mut connection = self.open_transport(Some(&full_cmd)).await?;
        connection.check_optional_second_okay(&full_cmd).await?;
        Ok(())
    }

    /// Remove all host-to-device port forward rules for this device (`killforward-all`).
    pub async fn forward_remove_all(&self) -> AdbResult<()> {
        let cmd = build_forward_remove_all_command();
        let mut connection = self.open_transport(Some(cmd)).await?;
        connection.check_optional_second_okay(cmd).await?;
        Ok(())
    }

    pub async fn forward_remote_port(&self, remote_port: u16) -> AdbResult<u16> {
        let remote = format!("tcp:{}", remote_port);

        if let Ok(existing_forwards) = self.forward_list().await {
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

        let local_port = crate::utils::get_free_port()?;
        let local = format!("tcp:{}", local_port);
        self.forward(&local, &remote, false).await?;
        Ok(local_port)
    }

    /// Create a device-to-host reverse port forward rule (`reverse:forward:<remote>;<local>`).
    pub async fn reverse(&self, remote: &str, local: &str, norebind: bool) -> AdbResult<()> {
        let full_cmd = build_reverse_command(remote, local, norebind);
        let mut connection = self.open_transport(None).await?;
        connection.send_cmd_then_check_okay(&full_cmd).await?;
        connection.check_optional_second_okay(&full_cmd).await?;
        Ok(())
    }

    /// List device-to-host reverse port forward rules (`reverse:list-forward`).
    pub async fn reverse_list(&self) -> AdbResult<Vec<ReverseItem>> {
        let cmd = build_reverse_list_command();
        let mut connection = self.open_transport(None).await?;
        connection.send_cmd_then_check_okay(cmd).await?;
        let content = connection.read_reverse_response(cmd).await?;
        Ok(extract_reverse_item_from_output(&content))
    }

    /// Remove a specific device-to-host reverse port forward rule (`reverse:killforward:<remote>`).
    pub async fn reverse_remove(&self, remote: &str) -> AdbResult<()> {
        if remote.is_empty() {
            return Err(AdbError::protocol_error(
                "reverse_remove remote spec must not be empty",
            ));
        }
        let cmd = build_reverse_remove_command(remote);
        let mut connection = self.open_transport(None).await?;
        connection.send_cmd_then_check_okay(&cmd).await?;
        connection.check_optional_second_okay(&cmd).await?;
        Ok(())
    }

    /// Remove all device-to-host reverse port forward rules (`reverse:killforward-all`).
    pub async fn reverse_remove_all(&self) -> AdbResult<()> {
        let cmd = build_reverse_remove_all_command();
        let mut connection = self.open_transport(None).await?;
        connection.send_cmd_then_check_okay(cmd).await?;
        connection.check_optional_second_okay(cmd).await?;
        Ok(())
    }

    /// Open a direct socket connection to a device endpoint (`tcp:<port>`,
    /// `localabstract:<name>`, `localfilesystem:<path>`, etc.).
    pub async fn create_connection(&self, endpoint: NetworkEndpoint) -> AdbResult<TcpStream> {
        let service = endpoint.to_adb_service()?;
        let mut connection = self.open_transport(None).await?;
        connection.send_cmd_then_check_okay(&service).await?;
        Ok(connection)
    }

    /// Legacy compatibility helper accepting `(NetworkType, address)`.
    pub async fn create_connection_with_type<S: Display>(
        &self,
        network_type: NetworkType,
        address: S,
    ) -> AdbResult<TcpStream> {
        let endpoint = NetworkEndpoint::from_network_type(network_type, address)?;
        self.create_connection(endpoint).await
    }

    pub async fn adb_output(&self, command: &[&str]) -> AdbResult<String> {
        let adb_ = adb_path()?;
        if !adb_.exists() {
            return Err(AdbError::from_display("adb not found"));
        }
        let serial = self
            .serial
            .as_deref()
            .ok_or_else(|| AdbError::protocol_error("device serial is required for adb_output"))?;
        let output = Command::new(adb_)
            .arg("-s")
            .arg(serial)
            .args(command)
            .output()
            .await?;
        command_output_to_result(command, output)
    }

    pub async fn tcpip(&self, port: u16) -> AdbResult<String> {
        let mut connection = self.open_transport(None).await?;
        let cmd = format!("tcpip:{}", port);
        connection.send_cmd_then_check_okay(&cmd).await?;
        connection.read_until_close().await
    }

    /// Push a local file to `remote` using the native ADB `sync:SEND` protocol
    /// (default mode `0o100644`, zero external `adb` subprocess).
    pub async fn push(&self, local: impl AsRef<Path>, remote: &str) -> AdbResult<()> {
        self.push_with_mode(local, remote, sync_protocol::DEFAULT_PUSH_MODE)
            .await?;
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
    pub async fn push_with_progress(
        &self,
        local: impl AsRef<Path>,
        remote: &str,
        progress: impl FnMut(TransferProgress) -> bool + Send,
    ) -> AdbResult<usize> {
        self.push_with_mode_and_progress(
            local,
            remote,
            sync_protocol::DEFAULT_PUSH_MODE,
            Some(progress),
        )
        .await
    }

    /// Push a local file to `remote` with an explicit POSIX permission mode
    /// (e.g. `0o755` or `0o100755`), returning total bytes transferred.
    pub async fn push_with_mode(
        &self,
        local: impl AsRef<Path>,
        remote: &str,
        mode: u32,
    ) -> AdbResult<usize> {
        self.push_with_mode_and_progress(local, remote, mode, None::<fn(TransferProgress) -> bool>)
            .await
    }

    /// Push a local file with an explicit mode and optional progress
    /// callback; see [`Self::push_with_progress`] for callback semantics.
    pub async fn push_with_mode_and_progress(
        &self,
        local: impl AsRef<Path>,
        remote: &str,
        mode: u32,
        progress: Option<impl FnMut(TransferProgress) -> bool + Send>,
    ) -> AdbResult<usize> {
        let local_path = local.as_ref();
        let mut file = AsyncFile::open(local_path).await?;
        let metadata = file.metadata().await.ok();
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
        let progress: Option<ProgressCallback<'_>> = match progress.as_mut() {
            Some(callback) => Some(callback),
            None => None,
        };
        let written = self
            .push_reader_inner(&mut file, remote, mode, mtime, total, progress)
            .await?;
        debug!(
            "sync SEND {:?} -> {} ({} bytes, mode {:o})",
            local_path,
            remote,
            written,
            sync_protocol::normalize_file_mode(mode)
        );
        Ok(written)
    }

    /// Stream an arbitrary async reader to `remote` via native ADB `sync:SEND`
    /// with the specified POSIX permission mode (normalized with `S_IFREG`).
    pub async fn push_reader<R: AsyncRead + Unpin>(
        &self,
        reader: R,
        remote: &str,
        mode: u32,
    ) -> AdbResult<usize> {
        let mtime = sync_protocol::current_unix_timestamp_u32();
        self.push_reader_with_mtime(reader, remote, mode, mtime)
            .await
    }

    /// Stream an arbitrary async reader to `remote` via native ADB `sync:SEND`
    /// with explicit permission mode and Unix `mtime` (seconds).
    pub async fn push_reader_with_mtime<R: AsyncRead + Unpin>(
        &self,
        reader: R,
        remote: &str,
        mode: u32,
        mtime: u32,
    ) -> AdbResult<usize> {
        self.push_reader_inner(reader, remote, mode, mtime, None, None)
            .await
    }

    /// Like [`Self::push_reader`], reporting byte progress. Pass the
    /// expected byte count as `total` when known so the callback can
    /// derive a percentage; the callback returning `false` cancels. See
    /// [`Self::push_with_progress`] for cancel/partial-file semantics.
    pub async fn push_reader_with_progress<R: AsyncRead + Unpin>(
        &self,
        reader: R,
        remote: &str,
        mode: u32,
        total: Option<u64>,
        mut progress: impl FnMut(TransferProgress) -> bool + Send,
    ) -> AdbResult<usize> {
        let mtime = sync_protocol::current_unix_timestamp_u32();
        self.push_reader_inner(reader, remote, mode, mtime, total, Some(&mut progress))
            .await
    }

    async fn push_reader_inner<R: AsyncRead + Unpin>(
        &self,
        mut reader: R,
        remote: &str,
        mode: u32,
        mtime: u32,
        total: Option<u64>,
        progress: Option<ProgressCallback<'_>>,
    ) -> AdbResult<usize> {
        let mut conn = self.open_transport(None).await?;
        sync_protocol::with_transfer_io_timeout(self.transfer_io_timeout, async {
            conn.send_cmd_then_check_okay("sync:").await
        })
        .await?;
        sync_protocol::write_send_stream_with_progress_timeout(
            &mut conn,
            &mut reader,
            remote,
            mode,
            mtime,
            total,
            progress,
            self.transfer_io_timeout,
        )
        .await
    }

    /// Pull a remote file to `dest` via native ADB `sync:RECV` using async `tokio::fs::File`.
    pub async fn pull(&self, src: &str, dest: impl AsRef<Path>) -> AdbResult<usize> {
        self.pull_inner(src, dest, None).await
    }

    /// Like [`Self::pull`], reporting byte progress. The total comes from
    /// a `sync:STAT` lookup before the transfer: only regular files yield
    /// a total (symlinks/directories/devices and failed lookups give
    /// `None`); note the v1 `STAT` size is 32-bit, so files of 4 GiB or
    /// more report a truncated total. The callback returning `false`
    /// cancels: at `transferred == 0` no local file is created,
    /// mid-transfer the partial file is left in place.
    pub async fn pull_with_progress(
        &self,
        src: &str,
        dest: impl AsRef<Path>,
        mut progress: impl FnMut(TransferProgress) -> bool + Send,
    ) -> AdbResult<usize> {
        self.pull_inner(src, dest, Some(&mut progress)).await
    }

    async fn pull_inner(
        &self,
        src: &str,
        dest: impl AsRef<Path>,
        mut progress: Option<ProgressCallback<'_>>,
    ) -> AdbResult<usize> {
        let total = match &progress {
            Some(_) => {
                sync_protocol::with_transfer_io_timeout(self.transfer_io_timeout, self.stat(src))
                    .await
                    .ok()
                    .and_then(|info| sync_protocol::regular_file_stat_total(info.mode, info.size))
            }
            None => None,
        };
        if let Some(callback) = progress.as_deref_mut() {
            if !callback(TransferProgress::new(0, total)) {
                return Err(AdbError::cancelled(0));
            }
        }
        let mut size = 0;
        let mut file = AsyncFile::create(dest.as_ref()).await?;
        let stream = sync_protocol::with_transfer_io_timeout(
            self.transfer_io_timeout,
            self.iter_content(src),
        )
        .await?;
        pin_mut!(stream);
        while let Some(chunk) =
            sync_protocol::with_transfer_io_timeout(self.transfer_io_timeout, async {
                Ok(stream.next().await)
            })
            .await?
        {
            let data = chunk?;
            file.write_all(&data).await?;
            size += data.len();
            if let Some(callback) = progress.as_deref_mut() {
                if !callback(TransferProgress::new(size as u64, total)) {
                    let _ = file.flush().await;
                    return Err(AdbError::cancelled(size as u64));
                }
            }
        }
        file.flush().await?;
        Ok(size)
    }

    pub async fn iter_directory(
        &self,
        path: &str,
    ) -> AdbResult<impl Stream<Item = AdbResult<(Vec<u8>, String)>>> {
        let mut conn = self.prepare_sync(path, "LIST").await?;
        Ok(stream! {
            loop {
                let id = match conn.recv_exact(4).await {
                    Ok(data) => data,
                    Err(e) => {
                        yield Err(e);
                        break;
                    }
                };
                if id.as_slice() == sync_protocol::ID_DONE {
                    break;
                } else if id.as_slice() == sync_protocol::ID_DENT {
                    let current_data = match conn.recv_exact(16).await {
                        Ok(data) => data,
                        Err(e) => {
                            yield Err(e);
                            break;
                        }
                    };
                    let name_length = match sync_protocol::parse_u32_le(&current_data[12..16]) {
                        Ok(len) => len as usize,
                        Err(e) => {
                            yield Err(e);
                            break;
                        }
                    };
                    let entry_path = match conn.read_string(name_length).await {
                        Ok(path) => path,
                        Err(e) => {
                            yield Err(e);
                            break;
                        }
                    };
                    yield Ok((current_data, entry_path));
                } else if id.as_slice() == sync_protocol::ID_FAIL {
                    let len_bytes = match conn.recv_exact(4).await {
                        Ok(b) => b,
                        Err(e) => {
                            yield Err(e);
                            break;
                        }
                    };
                    let len = match sync_protocol::parse_u32_le(&len_bytes) {
                        Ok(l) => l as usize,
                        Err(e) => {
                            yield Err(e);
                            break;
                        }
                    };
                    let reason = conn.read_string(len).await.unwrap_or_default();
                    yield Err(AdbError::protocol_error(format!("sync LIST failed: {}", reason)));
                    break;
                } else {
                    yield Err(AdbError::protocol_error(format!(
                        "Unexpected sync LIST frame id: {}",
                        String::from_utf8_lossy(&id)
                    )));
                    break;
                }
            }
        })
    }

    pub async fn exists(&self, path: &str) -> AdbResult<bool> {
        let file_info = self.stat(path).await?;
        Ok(file_info.mode != 0 || file_info.mtime != 0)
    }

    pub async fn stat(&self, path: &str) -> AdbResult<FileInfo> {
        let mut conn = self.prepare_sync(path, "STAT").await?;
        let id = conn.recv_exact(4).await?;
        if id.as_slice() == sync_protocol::ID_STAT {
            let current_data = conn.recv_exact(12).await?;
            return Ok(parse_file_info(current_data, path)?);
        }
        if id.as_slice() == sync_protocol::ID_FAIL {
            let len_bytes = conn.recv_exact(4).await?;
            let len = sync_protocol::parse_u32_le(&len_bytes)? as usize;
            let reason = conn.read_string(len).await?;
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

    pub async fn list(&self, path: &str) -> AdbResult<Vec<FileInfo>> {
        let stream = self.iter_directory(path).await?;
        let mut files = vec![];
        pin_mut!(stream);
        while let Some(data) = stream.next().await {
            let (binary_data, entry_path) = data?;
            files.push(parse_file_info(binary_data, entry_path)?);
        }
        Ok(files)
    }

    pub async fn read_text(&self, path: &str) -> AdbResult<impl Stream<Item = AdbResult<String>>> {
        let stream = self.iter_content(path).await?;
        Ok(stream! {
            pin_mut!(stream);
            while let Some(data) = stream.next().await {
                match data {
                    Ok(data) => {
                        yield Ok(String::from_utf8_lossy(&data).to_string());
                    }
                    Err(e) => {
                        yield Err(e);
                        break;
                    }
                }
            }
        })
    }

    pub async fn prepare_sync(&self, path: &str, command: &str) -> AdbResult<TcpStream> {
        debug!("sync {:?} path={:?}", command, path);
        let mut conn = self.open_transport(None).await?;
        conn.send_cmd_then_check_okay("sync:").await?;
        let command_id: [u8; 4] = command
            .as_bytes()
            .try_into()
            .map_err(|_| AdbError::protocol_error("sync command must be 4 bytes"))?;
        let total_byte = sync_protocol::encode_path_command(&command_id, path);
        conn.send_all(&total_byte).await?;
        Ok(conn)
    }

    pub async fn iter_content(
        &self,
        path: &str,
    ) -> AdbResult<impl Stream<Item = AdbResult<Vec<u8>>>> {
        let mut connection = self.prepare_sync(path, "RECV").await?;
        Ok(stream! {
            loop {
                let id: [u8; 4] = match connection.recv_exact(4).await {
                    Ok(data) => match data.try_into() {
                        Ok(id) => id,
                        Err(_) => {
                            yield Err(AdbError::protocol_error("Invalid sync frame id"));
                            break;
                        }
                    },
                    Err(e) => {
                        yield Err(e);
                        break;
                    }
                };
                let payload_len = match connection.recv_exact(4).await {
                    Ok(data) => {
                        let length: [u8; 4] = match data.try_into() {
                            Ok(length) => length,
                            Err(_) => {
                                yield Err(AdbError::protocol_error("Invalid sync frame length"));
                                break;
                            }
                        };
                        match sync_protocol::parse_recv_frame_header(id, length) {
                            Ok(sync_protocol::RecvFrameHeader::Done) => break,
                            Ok(sync_protocol::RecvFrameHeader::Payload { payload_len, .. }) => {
                                payload_len
                            }
                            Err(e) => {
                                yield Err(e);
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        yield Err(e);
                        break;
                    }
                };
                let payload = match connection.recv_exact(payload_len).await {
                    Ok(payload) => payload,
                    Err(e) => {
                        yield Err(e);
                        break;
                    }
                };

                match sync_protocol::parse_recv_frame(id, payload) {
                    Ok(RecvFrame::Data(data)) => yield Ok(data),
                    Ok(RecvFrame::Done) => break,
                    Ok(RecvFrame::Fail(message)) => {
                        yield Err(AdbError::protocol_error(message));
                        break;
                    }
                    Err(e) => {
                        yield Err(e);
                        break;
                    }
                }
            }
        })
    }

    /// Capture a device screenshot as raw PNG bytes via `exec:screencap -p`
    /// (zero disk I/O on device and host), stripping any stderr noise outside
    /// the PNG chunk boundaries.
    pub async fn screenshot(&self) -> AdbResult<Vec<u8>> {
        let raw = self.exec_bytes(["screencap", "-p"]).await?;
        Ok(common::sanitize_png_bytes(raw))
    }

    /// Capture a device screenshot and decode it into an [`image::RgbImage`]
    /// (requires optional feature `image`).
    #[cfg(feature = "image")]
    pub async fn screenshot_image(&self) -> AdbResult<image::RgbImage> {
        let png_bytes = self.screenshot().await?;
        let decoded = image::load_from_memory(&png_bytes).map_err(|err| {
            AdbError::parse_error(format!("Failed to decode screenshot PNG: {}", err))
        })?;
        Ok(decoded.into_rgb8())
    }

    pub async fn keyevent(&self, keycode: &str) -> AdbResult<String> {
        self.shell(["input", "keyevent", keycode]).await
    }

    pub async fn switch_screen(&self, status: bool) -> AdbResult<String> {
        if status {
            self.keyevent("224").await
        } else {
            self.keyevent("223").await
        }
    }

    pub async fn install(&self, path_or_url: &str) -> AdbResult<()> {
        let dst = format!(
            "/data/local/tmp/tmp-{}.apk",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis()
        );

        if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
            #[cfg(feature = "http")]
            {
                let resp = reqwest::get(path_or_url).await.map_err(|err| {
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
                let bytes = resp.bytes().await.map_err(|err| {
                    AdbError::network_error(format!("Failed to read APK response body: {}", err))
                })?;
                let mut cursor = std::io::Cursor::new(bytes);
                self.push_reader(&mut cursor, &dst, sync_protocol::DEFAULT_PUSH_MODE)
                    .await?;
            }
            #[cfg(not(feature = "http"))]
            {
                return Err(AdbError::unsupported(
                    "Installing APK from HTTP/HTTPS URL requires enabling the `http` feature",
                ));
            }
        } else {
            debug!("Pushing APK {} -> {}", path_or_url, dst);
            self.push(path_or_url, &dst).await?;
        }

        match self.install_remote(&dst, true).await {
            Ok(resp) => {
                debug!("Install APK succeeded: {}", resp.trim());
                Ok(())
            }
            Err(e) => {
                error!("Failed to install APK {}: {}", path_or_url, e);
                Err(e)
            }
        }
    }

    pub async fn install_remote(&self, path: &str, clean: bool) -> AdbResult<String> {
        let args = ["pm", "install", "-r", "-t", path];
        let output = self.shell(args).await?;
        if !output.contains("Success") {
            return Err(AdbError::command_failed("pm install", output.trim()));
        }
        if clean {
            let _ = self.shell(["rm", path]).await;
        }
        Ok(output)
    }

    pub async fn switch_airplane_mode(&self, status: bool) -> AdbResult<String> {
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
        self.shell(base_setting_cmd).await?;
        self.shell(base_am_cmd).await
    }

    pub async fn switch_wifi(&self, status: bool) -> AdbResult<String> {
        let mut args = vec!["svc", "wifi"];
        if status {
            args.push("enable");
        } else {
            args.push("disable");
        }
        self.shell(args).await
    }

    pub async fn click(&self, x: i32, y: i32) -> AdbResult<String> {
        self.shell(["input", "tap", &x.to_string(), &y.to_string()])
            .await
    }

    pub async fn swipe(
        &self,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        duration: i32,
    ) -> AdbResult<String> {
        self.shell([
            "input",
            "swipe",
            &x1.to_string(),
            &y1.to_string(),
            &x2.to_string(),
            &y2.to_string(),
            &duration.to_string(),
        ])
        .await
    }

    pub async fn send_keys(&self, keys: &str) -> AdbResult<String> {
        self.shell(["input", "text", keys]).await
    }

    pub async fn wlan_ip(&self) -> AdbResult<String> {
        let interface_commands = [
            ("wlan0", vec!["ip", "addr", "show", "dev", "wlan0"]),
            ("wlan0", vec!["ifconfig", "wlan0"]),
            ("eth0", vec!["ip", "addr", "show", "dev", "eth0"]),
            ("eth0", vec!["ifconfig", "eth0"]),
            ("", vec!["ip", "route", "get", "1.1.1.1"]),
        ];

        for (interface, cmd) in &interface_commands {
            if let Ok(result) = self.shell(cmd).await {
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

    pub async fn uninstall(&self, package_name: &str) -> AdbResult<String> {
        self.shell(build_uninstall_command(package_name)).await
    }

    pub async fn app_start(&self, package_name: &str) -> AdbResult<String> {
        self.shell(["am", "start", "-n", package_name]).await
    }

    pub async fn app_stop(&self, package_name: &str) -> AdbResult<String> {
        self.shell(["am", "force-stop", package_name]).await
    }

    pub async fn app_clear_data(&self, package_name: &str) -> AdbResult<String> {
        self.shell(["pm", "clear", package_name]).await
    }

    pub async fn app_info(&self, package_name: &str) -> Option<AppInfo> {
        let output = self
            .shell(["pm", "list", "packages", package_name])
            .await
            .ok()?;
        if !output.contains(&format!("package:{}", package_name)) {
            return None;
        }

        let app_info_output = self
            .shell(["dumpsys", "package", package_name])
            .await
            .ok()?;

        Some(common::populate_app_info(package_name, &app_info_output))
    }

    pub async fn if_screen_on(&self) -> AdbResult<bool> {
        let resp = self.shell(["dumpsys", "power"]).await?;
        Ok(resp.contains("mHoldingDisplaySuspendBlocker=true"))
    }

    pub async fn remove(&self, path: &str) -> AdbResult<String> {
        self.shell_trim(["rm", path]).await
    }

    pub async fn get_sdk_version(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::SdkVersion).await
    }

    pub async fn get_android_version(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::AndroidVersion)
            .await
    }

    pub async fn get_device_model(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::DeviceModel).await
    }

    pub async fn get_device_brand(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::DeviceBrand).await
    }

    pub async fn get_device_manufacturer(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::DeviceManufacturer)
            .await
    }

    pub async fn get_device_product(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::DeviceProduct)
            .await
    }

    pub async fn get_device_abi(&self) -> AdbResult<String> {
        self.run_text_command(DeviceTextCommand::DeviceAbi).await
    }

    pub async fn get_device_gpu(&self) -> AdbResult<String> {
        let data = self.shell(["dumpsys", "SurfaceFlinger"]).await?;
        for line in data.lines() {
            if line.starts_with("GLES:") {
                return Ok(line.to_string());
            }
        }
        Err(AdbError::parse_error(
            "Failed to find GLES line in dumpsys SurfaceFlinger output",
        ))
    }

    pub async fn logcat(
        &self,
        flush_exist: bool,
        extra_command: Option<AdbCommand>,
    ) -> AdbResult<impl Stream<Item = AdbResult<String>>> {
        if flush_exist {
            self.shell(["logcat", "-c"]).await?;
        }

        let cmd = extra_command.unwrap_or_else(|| vec!["logcat", "-v", "time"].into());
        let conn = self.shell_stream(cmd).await?;

        Ok(stream! {
            let mut reader = BufReader::new(conn);
            let mut buffer = String::new();
            loop {
                buffer.clear();
                match reader.read_line(&mut buffer).await {
                    Ok(0) => break,
                    Ok(_) => {
                        yield Ok(buffer.clone());
                    }
                    Err(e) => {
                        yield Err(AdbError::from(e));
                        break;
                    }
                }
            }
        })
    }
}
