# radb

[![crates.io](https://img.shields.io/crates/v/radb)](https://crates.io/crates/radb)
[![Docs](https://docs.rs/radb/badge.svg)](https://docs.rs/radb)

A production-grade async Rust implementation of [openatx/adbutils](https://github.com/openatx/adbutils) for interacting with Android devices using ADB (Android Debug Bridge).

## 📌 项目简介

`radb` 是一个基于 Rust + Tokio 实现的生产级异步 ADB 客户端库，同时提供可并存的 `blocking` 同步封装，覆盖设备热插拔监听、原生 `sync:SEND`/`RECV` 文件传输、`exec:` 原始二进制流、`shell,v2,raw:` 多路复用会话以及完整的 `forward`/`reverse` 生命周期管理。

## 🚀 快速开始

### 添加依赖

```toml
[dependencies]
radb = "0.3.0"
```

### 示例代码

#### 异步 API（默认）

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

#### 同步 API（可选 `--features blocking`，可与异步共存）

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

## ✅ 支持的功能

| 功能 | 描述 |
|------|------|
| ✅ 短连接模型 | `AdbClient` 存储 `SocketAddr`，每次请求独立建连，彻底消除单连接 `EOF` |
| ✅ 设备管理与热插拔 | `devices` / `devices_long`（完整 `DeviceState` 与 `u64` `transport_id`）、`track_devices` / `track_devices_long` |
| ✅ Shell 与二进制流 | `shell`、`exec_stream` / `exec_bytes`（零 `\r\n` 篡改）、`shell_v2_session` / `shell_v2` |
| ✅ 原生文件传输 | 原生 `sync:SEND` / `sync:RECV` / `STAT` / `LIST`（零外部 `adb` 子进程），支持进度回调、取消传输与可选传输空闲超时 |
| ✅ 端口转发与直连 | `forward` / `forward_list` / `forward_remove` / `forward_remove_all`、`reverse` / `reverse_list` / `reverse_remove` / `reverse_remove_all`、`create_connection` |
| ✅ 零落盘截图 | 默认通过 `exec:screencap -p` 直接返回原始 PNG `Vec<u8>`，可选 `image` 特性解码为 `RgbImage` |

## 🔧 特性开关（Features）

- `tokio_async`（默认）：兼容特性开关，核心异步 API 始终可用
- `blocking`：启用 `radb::blocking` 同步客户端封装（可与 `tokio_async` 及所有其他特性同时启用）
- `image`：启用 `AdbDevice::screenshot_image` 返回解码后的 `image::RgbImage`
- `http`：启用 `AdbDevice::install` 通过 HTTP/HTTPS URL 下载并安装 APK

## 🧪 测试

默认测试包含完整的本地 Mock ADB Server 协议集成测试，无需真机：

```powershell
cargo test --workspace
cargo test --workspace --all-features
```

真机集成测试需要显式设置 `RADB_TEST_SERIAL`：

```powershell
$env:RADB_TEST_SERIAL="emulator-5554"
cargo test --test async_integration
cargo test --features blocking --test blocking_integration
```

未设置 `RADB_TEST_SERIAL` 时，真机测试会直接跳过。

## 📄 许可证

该项目采用 MIT 协议开源。详情请参阅 [LICENSE](./LICENSE) 文件。
