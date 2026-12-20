//! # ADB Utils - Android Debug Bridge Utilities for Rust
//!
//! A production-grade async Rust library for interacting with Android devices through ADB
//! (Android Debug Bridge), with optional blocking wrappers that unify cleanly under Cargo
//! feature unification.
//!
//! ## Features
//!
//! - **Async First-Class Core**: Native Tokio async client storing `SocketAddr` and opening
//!   a fresh TCP stream per request (eliminating single-stream `EOF` bugs)
//! - **Additive Blocking API**: Enable `--features blocking` alongside async with zero conflicts
//! - **Device Hotplug Tracking**: Native `host:track-devices` / `host:track-devices-l` streams,
//!   full `DeviceState` preservation, and 64-bit `transport_id`
//! - **Native Sync File Transfer**: Native `sync:SEND` and `sync:RECV` with zero external `adb`
//!   subprocesses, supporting both local files (`tokio::fs`) and arbitrary `AsyncRead` streams
//! - **Binary & Framed Execution**: Zero-disk `exec:` raw binary streams and full-duplex
//!   `shell,v2,raw:` demultiplexing (`stdout`, `stderr`, `stdin`, `exit_code`)
//! - **Port Forwarding & Endpoints**: Complete `forward` and `reverse` lifecycle plus typed
//!   `NetworkEndpoint` (`Tcp`, `LocalAbstract`, `LocalFilesystem`)
//!
//! ## Quick Start
//!
//! ### Async API (Default)
//!
//! ```rust,no_run
//! use radb::prelude::*;
//!
//! #[tokio::main]
//! async fn main() -> AdbResult<()> {
//!     // Connect to ADB server (stores SocketAddr, fresh connection per request)
//!     let client = AdbClient::connect("127.0.0.1:5037").await?;
//!
//!     // Get device list with full DeviceState metadata
//!     let devices = client.list_devices().await?;
//!     let device = devices
//!         .into_iter()
//!         .next()
//!         .ok_or_else(|| AdbError::device_not_found("no device connected"))?;
//!
//!     // Execute shell,v2 command with separated stdout/stderr/exit_code
//!     let output = device.shell_v2(["echo", "Hello, ADB!"]).await?;
//!     println!("Output: {}", output.stdout_string_lossy());
//!
//!     // Capture raw PNG screenshot bytes via exec:screencap -p (zero disk I/O)
//!     let png_bytes = device.screenshot().await?;
//!     println!("Screenshot size: {} bytes", png_bytes.len());
//!
//!     Ok(())
//! }
//! ```
//!
//! ### Blocking API (Optional `--features blocking`)
//!
//! ```rust,no_run
//! # #[cfg(feature = "blocking")]
//! # mod blocking_example {
//! use radb::blocking::AdbClient;
//! use radb::{AdbError, AdbResult};
//!
//! fn main() -> AdbResult<()> {
//!     let client = AdbClient::connect("127.0.0.1:5037")?;
//!     let devices = client.list_devices()?;
//!     let device = devices
//!         .into_iter()
//!         .next()
//!         .ok_or_else(|| AdbError::device_not_found("no device connected"))?;
//!
//!     let result = device.shell(["echo", "Hello, ADB!"])?;
//!     println!("Output: {}", result);
//!
//!     let png_bytes = device.screenshot()?;
//!     println!("Screenshot size: {} bytes", png_bytes.len());
//!     Ok(())
//! }
//! # }
//! ```
//!
//! ## Feature Flags
//!
//! - `tokio_async`: Default compatibility feature (async core is always enabled)
//! - `blocking`: Enable `radb::blocking` synchronous wrappers (compatible with `tokio_async`)
//! - `image`: Enable `AdbDevice::screenshot_image` returning decoded `image::RgbImage`
//! - `http`: Enable HTTP/HTTPS APK downloads in `AdbDevice::install`
//!
//! ## Error Handling
//!
//! ```rust,no_run
//! use radb::prelude::*;
//!
//! let result: AdbResult<String> = Err(AdbError::command_failed(
//!     "shell invalid_command",
//!     "not found",
//! ));
//!
//! match result {
//!     Ok(output) => println!("Success: {}", output),
//!     Err(AdbError::CommandFailed { command, reason }) => {
//!         eprintln!("Command '{}' failed: {}", command, reason);
//!     }
//!     Err(AdbError::DeviceNotFound { serial }) => {
//!         eprintln!("Device '{}' not found", serial);
//!     }
//!     Err(e) => eprintln!("Other error: {}", e),
//! }
//! ```

// Core modules
pub mod beans;
pub mod client;
pub mod errors;
pub mod progress;
pub mod protocols;
pub mod sync_protocol;
pub mod utils;

// Top-level convenience re-exports
pub use beans::{
    AdbCommand, AdbDeviceInfo, AppInfo, DeviceLong, DeviceShort, DeviceState, FileInfo,
    ForwardItem, NetworkEndpoint, NetworkType, ReverseItem,
};
pub use client::{AdbClient, AdbDevice, DEFAULT_ADB_ADDR};
pub use errors::{AdbError, AdbResult};
pub use progress::{LocalProgressCallback, ProgressCallback, TransferProgress};
pub use protocols::{ShellV2Event, ShellV2Output, ShellV2Reader, ShellV2Session, ShellV2Writer};

// Prelude module for common imports
pub mod prelude {
    //! Common imports for ADB utilities.
    //!
    //! ```rust
    //! use radb::prelude::*;
    //! ```

    pub use crate::beans::{
        AdbCommand, AppInfo, DeviceLong, DeviceShort, DeviceState, FileInfo, ForwardItem,
        NetworkEndpoint, NetworkType, ReverseItem,
    };
    pub use crate::client::{AdbClient, AdbDevice, DEFAULT_ADB_ADDR};
    pub use crate::errors::{AdbError, AdbResult, AdbResultExt};
    pub use crate::progress::{LocalProgressCallback, ProgressCallback, TransferProgress};
    pub use crate::protocols::{
        ShellV2Event, ShellV2Output, ShellV2Reader, ShellV2Session, ShellV2Writer,
    };
    pub use crate::utils::{get_free_port, start_adb_server, start_adb_server_result};
    pub use futures_util::StreamExt;
    pub use tokio::net::TcpStream;
}

// Convenient type aliases
pub type Result<T> = std::result::Result<T, AdbError>;

// Version and metadata
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DESCRIPTION: &str = env!("CARGO_PKG_DESCRIPTION");
pub const AUTHORS: &str = env!("CARGO_PKG_AUTHORS");

// Library information
pub mod info {
    //! Library metadata and version information

    pub fn version() -> &'static str {
        crate::VERSION
    }

    pub fn description() -> &'static str {
        crate::DESCRIPTION
    }

    pub fn authors() -> &'static str {
        crate::AUTHORS
    }

    pub fn print_info() {
        println!("ADB Utils v{}", version());
        println!("Description: {}", description());
        println!("Authors: {}", authors());
    }
}

// Utilities module with public helpers
pub mod util {
    //! Utility functions for ADB operations

    pub use crate::utils::*;

    /// Check if ADB server is running on default loopback address (`127.0.0.1:5037`).
    pub fn is_adb_server_running() -> bool {
        crate::utils::is_local_adb_server_reachable()
    }

    /// Start ADB server if not running.
    pub fn ensure_adb_server() -> crate::AdbResult<()> {
        if !is_adb_server_running() {
            start_adb_server_result()?;
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        Ok(())
    }

    /// Get ADB server version (blocking convenience function).
    #[cfg(feature = "blocking")]
    pub fn get_adb_server_version() -> crate::AdbResult<String> {
        let client = crate::blocking::AdbClient::connect(crate::DEFAULT_ADB_ADDR)?;
        client.server_version()
    }

    /// Get ADB server version (async convenience function).
    pub async fn get_adb_server_version_async() -> crate::AdbResult<String> {
        let client = crate::AdbClient::connect(crate::DEFAULT_ADB_ADDR).await?;
        client.server_version().await
    }
}

/// Blocking/synchronous API (enabled via `--features blocking`, fully compatible with async).
///
/// Can be enabled alongside the default async core without Cargo feature conflicts.
#[cfg(feature = "blocking")]
pub mod blocking {
    pub use crate::client::blocking::{AdbClient, AdbDevice, LogcatIterator, ShellV2Session};
    pub use crate::protocols::blocking::AdbProtocol;
    pub use std::net::TcpStream;
}

/// Asynchronous API namespace powered by Tokio (always available).
pub mod r#async {
    pub use crate::client::{AdbClient, AdbDevice, DEFAULT_ADB_ADDR};
    pub use crate::protocols::shell_v2::{
        ShellV2Event, ShellV2Output, ShellV2Reader, ShellV2Session, ShellV2Writer,
    };
    pub use crate::protocols::tokio_async::AdbProtocol;
    pub use tokio::net::TcpStream;
}

// Builder pattern for common operations
pub mod builder {
    //! Builder patterns for client configuration.

    use crate::prelude::*;
    use std::net::ToSocketAddrs;

    /// Builder for ADB client configuration.
    pub struct AdbClientBuilder {
        addr: Option<String>,
        timeout: Option<std::time::Duration>,
    }

    impl AdbClientBuilder {
        /// Create a new client builder.
        pub fn new() -> Self {
            Self {
                addr: None,
                timeout: None,
            }
        }

        /// Set ADB server address (defaults to `127.0.0.1:5037`).
        pub fn addr<S: Into<String>>(mut self, addr: S) -> Self {
            self.addr = Some(addr.into());
            self
        }

        /// Set TCP connection timeout.
        pub fn timeout(mut self, timeout: std::time::Duration) -> Self {
            self.timeout = Some(timeout);
            self
        }

        /// Build an async [`AdbClient`] by resolving the address locally (no probe connect).
        pub fn build(self) -> AdbResult<AdbClient> {
            let resolved = match self.addr {
                Some(addr) => addr
                    .to_socket_addrs()?
                    .next()
                    .ok_or_else(|| AdbError::connection_failed("Failed to resolve address"))?,
                None => DEFAULT_ADB_ADDR,
            };
            let mut client = AdbClient::new(resolved);
            if let Some(timeout) = self.timeout {
                client = client.with_timeout(timeout);
            }
            Ok(client)
        }

        /// Build an async [`AdbClient`] and verify TCP connectivity to the ADB server.
        pub async fn build_async(self) -> AdbResult<AdbClient> {
            let addr = self.addr.unwrap_or_else(|| DEFAULT_ADB_ADDR.to_string());
            match self.timeout {
                Some(timeout) => AdbClient::connect_with_timeout(addr, timeout).await,
                None => AdbClient::connect(addr).await,
            }
        }

        /// Build a blocking [`crate::blocking::AdbClient`] and verify TCP connectivity.
        #[cfg(feature = "blocking")]
        pub fn build_blocking(self) -> AdbResult<crate::blocking::AdbClient> {
            let addr = self.addr.unwrap_or_else(|| DEFAULT_ADB_ADDR.to_string());
            match self.timeout {
                Some(timeout) => crate::blocking::AdbClient::connect_with_timeout(addr, timeout),
                None => crate::blocking::AdbClient::connect(addr),
            }
        }
    }

    impl Default for AdbClientBuilder {
        fn default() -> Self {
            Self::new()
        }
    }
}

// Testing utilities (only available in unit tests)
#[cfg(test)]
pub mod test_utils {
    //! Testing utilities for ADB operations

    use crate::prelude::*;

    pub fn setup_test_env() {
        let _ = crate::utils::start_adb_server_result();
        std::thread::sleep(std::time::Duration::from_millis(500));
    }

    #[cfg(feature = "blocking")]
    pub fn get_test_device() -> Option<crate::blocking::AdbDevice> {
        let client = crate::blocking::AdbClient::connect(DEFAULT_ADB_ADDR).ok()?;
        client.list_devices().ok()?.into_iter().next()
    }

    pub async fn get_test_device_async() -> Option<AdbDevice> {
        let client = AdbClient::connect(DEFAULT_ADB_ADDR).await.ok()?;
        client.list_devices().await.ok()?.into_iter().next()
    }
}

// Macros for common operations
#[macro_export]
macro_rules! adb_shell {
    ($device:expr, $($arg:expr),+) => {
        $device.shell([$($arg),+])
    };
}

#[macro_export]
macro_rules! adb_expect_device {
    ($client:expr) => {
        $client
            .list_devices()?
            .into_iter()
            .next()
            .ok_or_else(|| $crate::AdbError::device_not_found("No devices found"))?
    };
}

pub use anyhow;
pub use log;
pub use tokio;

#[cfg(feature = "blocking")]
pub use std::net;

// Documentation examples
#[cfg(doctest)]
doc_comment::doctest!("../README.md");

// Platform-specific checks
#[cfg(target_os = "android")]
compile_error!("This library is not intended to run on Android devices");

// Export the main ADB namespace for convenience
pub mod adb {
    //! Main ADB namespace with all core functionality

    pub use crate::beans::*;
    pub use crate::client::*;
    pub use crate::errors::*;
    pub use crate::prelude::*;
}
