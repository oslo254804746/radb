use crate::beans::{DeviceLong, DeviceShort, ForwardItem};
use crate::client::adb_device::AdbDevice;
use crate::client::common;
use crate::errors::{AdbError, AdbResult};
use crate::protocols::tokio_async::AdbProtocol;
use async_stream::stream;
use futures_core::Stream;
use futures_util::stream;
use std::fmt::Debug;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;
use tokio::net::{lookup_host, TcpStream, ToSocketAddrs};

/// Default ADB server TCP address (`127.0.0.1:5037`).
pub const DEFAULT_ADB_ADDR: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5037));

/// Production-grade asynchronous ADB server client.
///
/// Instead of holding a single persistent TCP stream (which causes `EOF` errors
/// after the ADB server closes the connection following a `host:*` request),
/// `AdbClient` stores the ADB server [`SocketAddr`] and establishes a fresh TCP
/// connection for every request or long-lived stream.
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
    /// Create a new `AdbClient` targeting `addr` without performing network I/O.
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            connect_timeout: None,
            transfer_io_timeout: None,
        }
    }

    /// Configure an optional connection timeout applied when opening TCP streams
    /// to the ADB server (does not impose idle read timeouts on long-lived streams).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// Return the configured ADB server socket address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Return the configured connection timeout, if any.
    pub fn connect_timeout(&self) -> Option<Duration> {
        self.connect_timeout
    }

    /// Opt-in idle timeout applied only to sync push/pull operations of
    /// devices created from this client (default `None` = no timeout).
    /// See `AdbDevice::with_transfer_io_timeout`.
    pub fn with_transfer_io_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.transfer_io_timeout = timeout;
        self
    }

    pub fn transfer_io_timeout(&self) -> Option<Duration> {
        self.transfer_io_timeout
    }

    /// Resolve an address into a `SocketAddr` without opening a probe TCP connection.
    pub async fn from_addr<A>(addr: A) -> AdbResult<Self>
    where
        A: ToSocketAddrs,
    {
        let resolved = lookup_host(addr)
            .await?
            .next()
            .ok_or_else(|| AdbError::connection_failed("Failed to resolve ADB server address"))?;
        Ok(Self::new(resolved))
    }

    /// Connect to an ADB server address, verifying TCP reachability and storing
    /// the resolved [`SocketAddr`] for subsequent per-request connections.
    pub async fn connect<A>(addr: A) -> AdbResult<Self>
    where
        A: ToSocketAddrs,
    {
        let stream = TcpStream::connect(addr).await?;
        let peer_addr = stream.peer_addr()?;
        drop(stream);
        Ok(Self::new(peer_addr))
    }

    /// Connect to an ADB server address with an explicit TCP connect timeout.
    pub async fn connect_with_timeout<A>(addr: A, timeout: Duration) -> AdbResult<Self>
    where
        A: ToSocketAddrs,
    {
        let stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| AdbError::timeout(timeout.as_secs().max(1)))??;
        let peer_addr = stream.peer_addr()?;
        drop(stream);
        Ok(Self::new(peer_addr).with_timeout(timeout))
    }

    async fn open_stream(&self) -> AdbResult<TcpStream> {
        if let Some(timeout) = self.connect_timeout {
            tokio::time::timeout(timeout, TcpStream::connect(self.addr))
                .await
                .map_err(|_| AdbError::timeout(timeout.as_secs().max(1)))?
                .map_err(AdbError::from)
        } else {
            Ok(TcpStream::connect(self.addr).await?)
        }
    }

    /// Create an [`AdbDevice`] handle targeting a device by serial number.
    pub fn device<S: Into<String>>(&self, serial: S) -> AdbDevice {
        let mut device = AdbDevice::new(serial, self.addr);
        device.connect_timeout = self.connect_timeout;
        device.transfer_io_timeout = self.transfer_io_timeout;
        device
    }

    /// Create an [`AdbDevice`] handle targeting a device by 64-bit `transport_id`.
    pub fn device_by_transport_id(&self, transport_id: u64) -> AdbDevice {
        let mut device = AdbDevice::with_transport_id(transport_id, self.addr);
        device.connect_timeout = self.connect_timeout;
        device.transfer_io_timeout = self.transfer_io_timeout;
        device
    }

    /// Build an [`AdbDevice`] handle from a [`DeviceShort`] entry.
    pub fn device_from_short(&self, info: &DeviceShort) -> AdbDevice {
        let mut device = AdbDevice::from_device_short(info, self.addr);
        device.connect_timeout = self.connect_timeout;
        device.transfer_io_timeout = self.transfer_io_timeout;
        device
    }

    /// Build an [`AdbDevice`] handle from a [`DeviceLong`] entry.
    pub fn device_from_long(&self, info: &DeviceLong) -> AdbDevice {
        let mut device = AdbDevice::from_device_long(info, self.addr);
        device.connect_timeout = self.connect_timeout;
        device.transfer_io_timeout = self.transfer_io_timeout;
        device
    }

    /// Parse `host:devices` lines into [`AdbDevice`] handles while preserving device state.
    pub fn parse_device_list_lines<T>(lines: &str, addr: T) -> AdbResult<Vec<AdbDevice<T>>>
    where
        T: ToSocketAddrs + Clone + Debug,
    {
        Ok(common::parse_device_short_list(lines)
            .into_iter()
            .map(|entry| AdbDevice::from_device_short(&entry, addr.clone()))
            .collect())
    }

    /// Parse `host:devices-l` lines into [`AdbDevice`] handles while preserving state,
    /// `transport_id`, and device properties (`usb`, `product`, `model`, `device`).
    pub fn parse_device_long_lines<T>(lines: &str, addr: T) -> AdbResult<Vec<AdbDevice<T>>>
    where
        T: ToSocketAddrs + Clone + Debug,
    {
        Ok(common::parse_device_long_list(lines)
            .into_iter()
            .map(|entry| AdbDevice::from_device_long(&entry, addr.clone()))
            .collect())
    }

    /// Query `host:version` and return the decimal server protocol version string.
    pub async fn server_version(&self) -> AdbResult<String> {
        let mut stream = self.open_stream().await?;
        stream.send_cmd_then_check_okay("host:version").await?;
        let version_string = stream.read_response().await?;
        let version = usize::from_str_radix(version_string.trim(), 16)?;
        Ok(version.to_string())
    }

    /// Shut down the ADB server (`host:kill`).
    pub async fn server_kill(&self) -> AdbResult<()> {
        let mut stream = self.open_stream().await?;
        stream.send_cmd_then_check_okay("host:kill").await?;
        Ok(())
    }

    /// Connect the ADB server to a networked device (`host:connect:<addr>`).
    pub async fn connect_device(&self, serial: &str) -> AdbResult<String> {
        if serial.is_empty() {
            return Err(AdbError::protocol_error("serial must not be empty"));
        }
        let mut stream = self.open_stream().await?;
        let command = format!("host:connect:{}", serial);
        stream.send_cmd_then_check_okay(&command).await?;
        stream.read_response().await
    }

    /// Disconnect a networked device from the ADB server (`host:disconnect:<addr>`).
    pub async fn disconnect_device(&self, serial: &str) -> AdbResult<String> {
        if serial.is_empty() {
            return Err(AdbError::protocol_error("serial must not be empty"));
        }
        let mut stream = self.open_stream().await?;
        let command = format!("host:disconnect:{}", serial);
        stream.send_cmd_then_check_okay(&command).await?;
        stream.read_response().await
    }

    /// Query `host:devices` and return typed [`DeviceShort`] entries with complete [`crate::beans::DeviceState`].
    pub async fn devices(&self) -> AdbResult<Vec<DeviceShort>> {
        let mut stream = self.open_stream().await?;
        stream.send_cmd_then_check_okay("host:devices").await?;
        let resp = stream.read_response().await?;
        Ok(common::parse_device_short_list(&resp))
    }

    /// Query `host:devices-l` and return typed [`DeviceLong`] entries with state,
    /// `usb`, `product`, `model`, `device`, and 64-bit `transport_id`.
    pub async fn devices_long(&self) -> AdbResult<Vec<DeviceLong>> {
        let mut stream = self.open_stream().await?;
        stream.send_cmd_then_check_okay("host:devices-l").await?;
        let resp = stream.read_response().await?;
        Ok(common::parse_device_long_list(&resp))
    }

    /// Query `host:devices` and return [`AdbDevice`] handles with populated [`crate::beans::DeviceState`].
    pub async fn list_devices(&self) -> AdbResult<Vec<AdbDevice>> {
        let devices = self.devices().await?;
        Ok(devices
            .iter()
            .map(|entry| self.device_from_short(entry))
            .collect())
    }

    /// Query `host:devices-l` and return [`AdbDevice`] handles with populated state,
    /// `transport_id`, and metadata properties.
    pub async fn list_devices_long(&self) -> AdbResult<Vec<AdbDevice>> {
        let devices = self.devices_long().await?;
        Ok(devices
            .iter()
            .map(|entry| self.device_from_long(entry))
            .collect())
    }

    /// List all devices as an async stream.
    pub async fn iter_devices(&self) -> AdbResult<impl Stream<Item = AdbDevice>> {
        let devices = self.list_devices().await?;
        Ok(stream::iter(devices))
    }

    /// List all host port-forwarding rules across all devices (`host:list-forward`).
    pub async fn forward_list(&self) -> AdbResult<Vec<ForwardItem>> {
        let mut stream = self.open_stream().await?;
        stream.send_cmd_then_check_okay("host:list-forward").await?;
        let resp = stream.read_response().await?;
        Ok(common::extract_forward_item_from_output(&resp))
    }

    /// Open a long-lived `host:track-devices` connection and stream real-time
    /// device list snapshots on every USB/wireless plug, unplug, or state change.
    pub async fn track_devices(
        &self,
    ) -> AdbResult<impl Stream<Item = AdbResult<Vec<DeviceShort>>>> {
        let mut conn = self.open_stream().await?;
        conn.send_cmd_then_check_okay("host:track-devices").await?;
        Ok(stream! {
            loop {
                match conn.read_response_opt().await {
                    Ok(Some(payload)) => {
                        yield Ok(common::parse_device_short_list(&payload));
                    }
                    Ok(None) => break,
                    Err(err) => {
                        yield Err(err);
                        break;
                    }
                }
            }
        })
    }

    /// Open a long-lived `host:track-devices-l` connection and stream detailed
    /// device snapshots (including `transport_id: Option<u64>`, `model`, `product`, `usb`, `device`).
    pub async fn track_devices_long(
        &self,
    ) -> AdbResult<impl Stream<Item = AdbResult<Vec<DeviceLong>>>> {
        let mut conn = self.open_stream().await?;
        conn.send_cmd_then_check_okay("host:track-devices-l")
            .await?;
        Ok(stream! {
            loop {
                match conn.read_response_opt().await {
                    Ok(Some(payload)) => {
                        yield Ok(common::parse_device_long_list(&payload));
                    }
                    Ok(None) => break,
                    Err(err) => {
                        yield Err(err);
                        break;
                    }
                }
            }
        })
    }
}
