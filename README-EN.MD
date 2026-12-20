# radb

[![crates.io](https://img.shields.io/crates/v/radb)](https://crates.io/crates/radb)
[![Docs](https://docs.rs/radb/badge.svg)](https://docs.rs/radb)

A production-grade async Rust implementation of [openatx/adbutils](https://github.com/openatx/adbutils) for interacting with Android devices using ADB (Android Debug Bridge).

## 📌 Project Overview

`radb` is a production-grade async ADB client library built on Rust + Tokio, accompanied by a coexisting `blocking` synchronous wrapper. It covers hotplug device tracking, native `sync:SEND`/`RECV` file transfers, raw `exec:` binary streams, multiplexed `shell,v2,raw:` sessions, and full `forward`/`reverse` lifecycle management.

## 🚀 Quick Start

### Add Dependency

```toml
[dependencies]
radb = "0.3.0"
```

### Example Code

#### Async API (Default)

```rust,no_run
use radb::{AdbClient, AdbResult};

#[tokio::main]
async fn main() -> AdbResult<()> {
    let client = AdbClient::connect("127.0.0.1:5037").await?;
    let devices = client.list_devices().await?;

    for device in devices {
        println!("{:?} ({:?})", device.serial, device.state);
        let output = device.shell_v2(["echo", "Hello Android"]).await?;
        println!("stdout={} exit={:?}", output.stdout_string_lossy(), output.exit_code);
    }

    Ok(())
}
```

#### Blocking API (Optional `--features blocking`, coexists with async)

```rust,no_run
# #[cfg(feature = "blocking")]
# mod blocking_example {
use radb::blocking::AdbClient;
use radb::AdbResult;

fn main() -> AdbResult<()> {
    let client = AdbClient::connect("127.0.0.1:5037")?;
    let mut devices = client.iter_devices()?;

    if let Some(device) = devices.next() {
        println!("{:?} ({:?})", device.serial, device.state);
        let output = device.shell(["echo", "Hello Android"])?;
        println!("{}", output);
    }

    Ok(())
}
# }
```

## ✅ Supported Features

| Feature | Description |
|---------|-------------|
| ✅ Short-Lived Connections | `AdbClient` stores `SocketAddr` and opens independent connections per request, eliminating single-socket `EOF` |
| ✅ Device & Hotplug Tracking | `devices` / `devices_long` (typed `DeviceState` and `u64` `transport_id`), `track_devices` / `track_devices_long` |
| ✅ Shell & Binary Streams | `shell`, `exec_stream` / `exec_bytes` (zero `\r\n` mangling), `shell_v2_session` / `shell_v2` |
| ✅ Native File Sync | Native `sync:SEND` / `sync:RECV` / `STAT` / `LIST` (zero external `adb` subprocesses) with progress callbacks, cancellation, and opt-in transfer I/O timeouts |
| ✅ Port Forwarding & Direct Sockets | `forward` / `forward_list` / `forward_remove` / `forward_remove_all`, `reverse` / `reverse_list` / `reverse_remove` / `reverse_remove_all`, `create_connection` |
| ✅ Zero-Tempfile Screenshots | Returns raw PNG `Vec<u8>` via `exec:screencap -p` by default, with optional `image` decoding to `RgbImage` |

## 🔧 Feature Flags

- `tokio_async` (default): Compatibility feature flag; core async API is always available
- `blocking`: Enables the `radb::blocking` synchronous wrapper (can be enabled alongside `tokio_async` and all other features)
- `image`: Enables `AdbDevice::screenshot_image` returning a decoded `image::RgbImage`
- `http`: Enables `AdbDevice::install` to download and install APKs from HTTP/HTTPS URLs

## 🧪 Testing

Default tests include full local Mock ADB Server protocol integration tests and do not require a physical device:

```powershell
cargo test --workspace
cargo test --workspace --all-features
```

Hardware integration tests require setting `RADB_TEST_SERIAL` explicitly:

```powershell
$env:RADB_TEST_SERIAL="emulator-5554"
cargo test --test async_integration
cargo test --features blocking --test blocking_integration
```

When `RADB_TEST_SERIAL` is not set, hardware tests skip automatically.

## 📄 License

This project is licensed under the MIT License. See the [LICENSE](./LICENSE) file for details.

