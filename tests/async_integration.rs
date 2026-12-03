use futures_util::{pin_mut, StreamExt};
use radb::{
    AdbClient, AdbDevice, AdbError, DeviceState, NetworkEndpoint, ShellV2Event, DEFAULT_ADB_ADDR,
};
use std::io::{Cursor, Read, Write};
use std::net::{SocketAddr, TcpListener as StdTcpListener, TcpStream as StdTcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener as AsyncTcpListener;
use tokio::sync::Mutex as AsyncMutex;

/// Serializes tests that mutate global ADB forward/reverse tables so default
/// multi-threaded `cargo test` runs never race against each other.
static GLOBAL_PORT_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

static UNIQUE_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_tag(prefix: &str) -> String {
    let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}_{}_{}", prefix, std::process::id(), seq)
}

fn test_serial() -> Option<String> {
    std::env::var("RADB_TEST_SERIAL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Connect to an already-running ADB server on `127.0.0.1:5037` without spawning
/// external `adb` subprocesses. Falls back to `ensure_adb_server()` only if the
/// server port is not listening yet.
async fn configured_client_and_serial(
) -> Result<Option<(AdbClient, String)>, Box<dyn std::error::Error>> {
    let Some(serial) = test_serial() else {
        return Ok(None);
    };

    let client = match AdbClient::connect(DEFAULT_ADB_ADDR).await {
        Ok(client) => client,
        Err(_) => {
            radb::util::ensure_adb_server()?;
            AdbClient::connect(DEFAULT_ADB_ADDR).await?
        }
    };

    Ok(Some((client, serial)))
}

/// Allocate `N` distinct ephemeral loopback TCP ports without port-reuse races.
fn allocate_distinct_local_ports<const N: usize>() -> Result<[u16; N], Box<dyn std::error::Error>> {
    let mut listeners = Vec::with_capacity(N);
    let mut ports = [0_u16; N];
    for slot in &mut ports {
        let listener = StdTcpListener::bind("127.0.0.1:0")?;
        *slot = listener.local_addr()?.port();
        listeners.push(listener);
    }
    drop(listeners);
    Ok(ports)
}

fn deterministic_binary_payload(size: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(size);
    // Explicitly include NUL, CR, LF, CRLF, and 0xFF at the start and across 64 KiB boundaries.
    let sentinel = b"RADB\0\r\n\n\xff\x00\xfeSYNC_BOUNDARY\r\n";
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;

    while data.len() < size {
        let pos = data.len();
        if pos == 0 || pos % 65_536 == 0 || (pos + 8) % 65_536 == 0 {
            let take = sentinel.len().min(size - pos);
            data.extend_from_slice(&sentinel[..take]);
            continue;
        }
        // Deterministic xorshift64 pseudo-random byte stream.
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        let take = bytes.len().min(size - pos);
        data.extend_from_slice(&bytes[..take]);
    }
    data
}

fn throughput_kbs(bytes: usize, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 {
        return 0.0;
    }
    (bytes as f64 / 1024.0) / secs
}

fn contains_png_iend_chunk(png: &[u8]) -> bool {
    const IEND_CHUNK: [u8; 12] = [
        0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];
    png.windows(IEND_CHUNK.len()).any(|w| w == IEND_CHUNK)
}

/// Panic-safe synchronous raw-TCP ADB helpers used exclusively by RAII `Drop`
/// guards so cleanup succeeds even during panic unwinds or inside any Tokio runtime
/// and under any Cargo feature set (including `--no-default-features`).
mod sync_cleanup {
    use super::*;

    fn connect(addr: SocketAddr) -> std::io::Result<StdTcpStream> {
        let stream = StdTcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        Ok(stream)
    }

    fn send_cmd_and_check_okay(stream: &mut StdTcpStream, cmd: &str) -> std::io::Result<()> {
        let packet = format!("{:04x}{}", cmd.len(), cmd);
        stream.write_all(packet.as_bytes())?;
        stream.flush()?;
        let mut status = [0_u8; 4];
        stream.read_exact(&mut status)?;
        if &status == b"OKAY" {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "ADB cleanup command '{}' returned {:?}",
                cmd,
                String::from_utf8_lossy(&status)
            )))
        }
    }

    pub fn shell_best_effort(addr: SocketAddr, serial: &str, shell_cmd: &str) {
        let Ok(mut stream) = connect(addr) else {
            return;
        };
        if send_cmd_and_check_okay(&mut stream, &format!("host:transport:{serial}")).is_err() {
            return;
        }
        if send_cmd_and_check_okay(&mut stream, &format!("shell:{shell_cmd}")).is_err() {
            return;
        }
        let mut sink = [0_u8; 256];
        while let Ok(n) = stream.read(&mut sink) {
            if n == 0 {
                break;
            }
        }
    }

    pub fn host_serial_best_effort(addr: SocketAddr, serial: &str, cmd: &str) {
        let Ok(mut stream) = connect(addr) else {
            return;
        };
        if send_cmd_and_check_okay(&mut stream, &format!("host-serial:{serial}:{cmd}")).is_err() {
            return;
        }
        let mut second = [0_u8; 4];
        let _ = stream.read(&mut second);
    }

    pub fn reverse_best_effort(addr: SocketAddr, serial: &str, cmd: &str) {
        let Ok(mut stream) = connect(addr) else {
            return;
        };
        if send_cmd_and_check_okay(&mut stream, &format!("host:transport:{serial}")).is_err() {
            return;
        }
        if send_cmd_and_check_okay(&mut stream, cmd).is_err() {
            return;
        }
        let mut second = [0_u8; 4];
        let _ = stream.read(&mut second);
    }
}

/// RAII Drop Guard for temporary files under `/data/local/tmp/radb_async_*`.
struct RemoteFileGuard {
    addr: SocketAddr,
    serial: String,
    remote_path: String,
    active: bool,
}

impl RemoteFileGuard {
    fn new(addr: SocketAddr, serial: impl Into<String>, remote_path: impl Into<String>) -> Self {
        let remote_path = remote_path.into();
        assert!(
            remote_path.starts_with("/data/local/tmp/radb_async_"),
            "refusing to guard non-test remote path: {remote_path}"
        );
        Self {
            addr,
            serial: serial.into(),
            remote_path,
            active: true,
        }
    }

    fn path(&self) -> &str {
        &self.remote_path
    }

    async fn cleanup(mut self, device: &AdbDevice) {
        let _ = device
            .shell_v2(format!("rm -f '{}'", self.remote_path))
            .await;
        self.active = false;
    }
}

impl Drop for RemoteFileGuard {
    fn drop(&mut self) {
        if self.active {
            sync_cleanup::shell_best_effort(
                self.addr,
                &self.serial,
                &format!("rm -f '{}'", self.remote_path),
            );
            self.active = false;
        }
    }
}

/// RAII Drop Guard for ADB host-to-device forward rules.
struct ForwardRulesGuard {
    addr: SocketAddr,
    serial: String,
    remove_all_on_drop: bool,
    locals: Vec<String>,
    active: bool,
}

impl ForwardRulesGuard {
    fn new(addr: SocketAddr, serial: impl Into<String>, remove_all_on_drop: bool) -> Self {
        Self {
            addr,
            serial: serial.into(),
            remove_all_on_drop,
            locals: Vec::new(),
            active: true,
        }
    }

    fn track(&mut self, local: impl Into<String>) {
        self.locals.push(local.into());
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for ForwardRulesGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if self.remove_all_on_drop {
            sync_cleanup::host_serial_best_effort(self.addr, &self.serial, "killforward-all");
        } else {
            for local in &self.locals {
                sync_cleanup::host_serial_best_effort(
                    self.addr,
                    &self.serial,
                    &format!("killforward:{local}"),
                );
            }
        }
        self.active = false;
    }
}

/// RAII Drop Guard for ADB device-to-host reverse rules.
struct ReverseRulesGuard {
    addr: SocketAddr,
    serial: String,
    remove_all_on_drop: bool,
    remotes: Vec<String>,
    active: bool,
}

impl ReverseRulesGuard {
    fn new(addr: SocketAddr, serial: impl Into<String>, remove_all_on_drop: bool) -> Self {
        Self {
            addr,
            serial: serial.into(),
            remove_all_on_drop,
            remotes: Vec::new(),
            active: true,
        }
    }

    fn track(&mut self, remote: impl Into<String>) {
        self.remotes.push(remote.into());
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for ReverseRulesGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if self.remove_all_on_drop {
            sync_cleanup::reverse_best_effort(self.addr, &self.serial, "reverse:killforward-all");
        } else {
            for remote in &self.remotes {
                sync_cleanup::reverse_best_effort(
                    self.addr,
                    &self.serial,
                    &format!("reverse:killforward:{remote}"),
                );
            }
        }
        self.active = false;
    }
}

#[tokio::test]
async fn push_pull_round_trip_skips_without_radb_test_serial(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((client, serial)) = configured_client_and_serial().await? else {
        return Ok(());
    };
    let device = client.device(&serial);

    let mut local = tempfile::NamedTempFile::new()?;
    let expected = b"radb\0async\xffroundtrip\n".to_vec();
    local.write_all(&expected)?;
    local.flush()?;

    let remote = format!("/data/local/tmp/{}.bin", unique_tag("radb_async_roundtrip"));
    let remote_guard = RemoteFileGuard::new(client.addr(), &serial, remote);
    let pulled_dir = tempfile::tempdir()?;
    let pulled_path = pulled_dir.path().join("pulled.bin");

    let start = Instant::now();
    device.push(local.path(), remote_guard.path()).await?;
    let pulled_size = device.pull(remote_guard.path(), &pulled_path).await?;
    let elapsed = start.elapsed();

    let actual = std::fs::read(&pulled_path)?;
    remote_guard.cleanup(&device).await;

    assert_eq!(pulled_size, expected.len());
    assert_eq!(actual, expected);
    println!(
        "[async][metric] small push+pull roundtrip: {} bytes in {} ms",
        expected.len(),
        elapsed.as_millis()
    );
    Ok(())
}

#[tokio::test]
async fn screenshot_skips_without_radb_test_serial() -> Result<(), Box<dyn std::error::Error>> {
    let Some((client, serial)) = configured_client_and_serial().await? else {
        return Ok(());
    };
    let device = client.device(&serial);

    let start = Instant::now();
    let png = device.screenshot().await?;
    let elapsed = start.elapsed();

    assert!(
        png.starts_with(b"\x89PNG\r\n\x1a\n"),
        "screenshot must begin with PNG signature"
    );
    assert!(
        contains_png_iend_chunk(&png),
        "screenshot must contain complete PNG IEND chunk"
    );
    println!(
        "[async][metric] screenshot (zero-disk exec:screencap -p): {} bytes in {} ms ({:.1} KB/s)",
        png.len(),
        elapsed.as_millis(),
        throughput_kbs(png.len(), elapsed)
    );

    #[cfg(feature = "image")]
    {
        let img_start = Instant::now();
        let image = device.screenshot_image().await?;
        let img_elapsed = img_start.elapsed();
        let (width, height) = image.dimensions();
        assert!(
            width > 0 && height > 0,
            "decoded screenshot dimensions must be > 0"
        );
        println!(
            "[async][metric] screenshot_image: {}x{} RGB decoded in {} ms",
            width,
            height,
            img_elapsed.as_millis()
        );
    }

    Ok(())
}

/// Scenario 1: On-demand short-connection `AdbClient`, `transport_id` (`u64`),
/// and long-lived `track_devices` / `track_devices_long` streaming.
#[tokio::test]
async fn client_short_connections_transport_id_and_track_devices(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((client, serial)) = configured_client_and_serial().await? else {
        return Ok(());
    };

    let rounds = 4;
    let multi_start = Instant::now();
    let mut expected_version: Option<String> = None;
    let mut target_transport_id: Option<u64> = None;

    for round in 0..rounds {
        let version = client.server_version().await?;
        let version_num: u32 = version.parse()?;
        assert!(version_num > 0, "ADB server version should be positive");
        if let Some(ref prev) = expected_version {
            assert_eq!(prev, &version, "server_version changed between rounds");
        } else {
            expected_version = Some(version);
        }

        let short_list = client.devices().await?;
        let short_entry = short_list
            .iter()
            .find(|d| d.serial == serial)
            .unwrap_or_else(|| panic!("target serial missing in devices() round {round}"));
        assert_eq!(short_entry.state, DeviceState::Device);

        let long_list = client.devices_long().await?;
        let long_entry = long_list
            .iter()
            .find(|d| d.serial == serial)
            .unwrap_or_else(|| panic!("target serial missing in devices_long() round {round}"));
        assert_eq!(long_entry.state, DeviceState::Device);
        assert!(
            long_entry.model.as_deref().is_some_and(|m| !m.is_empty()),
            "devices_long() must include non-empty model"
        );
        assert!(
            long_entry.product.as_deref().is_some_and(|p| !p.is_empty()),
            "devices_long() must include non-empty product"
        );
        assert!(
            long_entry.device.as_deref().is_some_and(|d| !d.is_empty()),
            "devices_long() must include non-empty device"
        );
        let tid = long_entry
            .transport_id
            .expect("devices_long() must include transport_id");
        assert!(tid > 0, "transport_id must be > 0");
        target_transport_id = Some(tid);

        let handle_list = client.list_devices().await?;
        let handle_short = handle_list
            .iter()
            .find(|d| d.serial.as_deref() == Some(serial.as_str()))
            .unwrap_or_else(|| panic!("target serial missing in list_devices() round {round}"));
        assert_eq!(handle_short.state, Some(DeviceState::Device));

        let handle_long_list = client.list_devices_long().await?;
        let handle_long = handle_long_list
            .iter()
            .find(|d| d.serial.as_deref() == Some(serial.as_str()))
            .unwrap_or_else(|| {
                panic!("target serial missing in list_devices_long() round {round}")
            });
        assert_eq!(handle_long.state, Some(DeviceState::Device));
        assert_eq!(handle_long.transport_id, Some(tid));
        assert!(handle_long
            .properties
            .get("model")
            .is_some_and(|v| !v.is_empty()));
        assert!(handle_long
            .properties
            .get("product")
            .is_some_and(|v| !v.is_empty()));
        assert!(handle_long
            .properties
            .get("device")
            .is_some_and(|v| !v.is_empty()));
    }
    let multi_elapsed = multi_start.elapsed();
    let tid = target_transport_id.expect("transport_id captured");

    // Verify `device_by_transport_id(tid)` produces identical results to `device(&serial)`.
    let tid_start = Instant::now();
    let by_serial = client.device(&serial);
    let by_tid = client.device_by_transport_id(tid);

    let state_by_serial = by_serial.get_state().await?;
    let state_by_tid = by_tid.get_state().await?;
    assert_eq!(state_by_serial, "device");
    assert_eq!(state_by_tid, state_by_serial);

    let serialno_by_tid = by_tid.get_serialno().await?;
    assert_eq!(serialno_by_tid, serial);

    let features_by_serial = by_serial.get_features().await?;
    let features_by_tid = by_tid.get_features().await?;
    assert!(!features_by_serial.is_empty());
    assert_eq!(features_by_tid, features_by_serial);

    let check_cmd = "echo RADB_TID_OUT; echo RADB_TID_ERR >&2; exit 19";
    let v2_by_serial = by_serial.shell_v2(check_cmd).await?;
    let v2_by_tid = by_tid.shell_v2(check_cmd).await?;
    assert_eq!(v2_by_tid, v2_by_serial);
    assert_eq!(v2_by_tid.stdout, b"RADB_TID_OUT\n");
    assert_eq!(v2_by_tid.stderr, b"RADB_TID_ERR\n");
    assert_eq!(v2_by_tid.exit_code, Some(19));
    let tid_elapsed = tid_start.elapsed();

    // Verify `track_devices()` and `track_devices_long()` immediately yield initial snapshots
    // and stay idle/open for 3.5s without premature EOF or error.
    let track_start = Instant::now();
    let short_stream = client.track_devices().await?;
    let long_stream = client.track_devices_long().await?;
    pin_mut!(short_stream);
    pin_mut!(long_stream);

    let first_short = tokio::time::timeout(Duration::from_secs(3), short_stream.next())
        .await
        .expect("track_devices initial snapshot timed out")
        .expect("track_devices ended before initial snapshot")?;
    let tracked_short = first_short
        .iter()
        .find(|d| d.serial == serial)
        .expect("target serial missing from track_devices initial snapshot");
    assert_eq!(tracked_short.state, DeviceState::Device);

    let first_long = tokio::time::timeout(Duration::from_secs(3), long_stream.next())
        .await
        .expect("track_devices_long initial snapshot timed out")
        .expect("track_devices_long ended before initial snapshot")?;
    let tracked_long = first_long
        .iter()
        .find(|d| d.serial == serial)
        .expect("target serial missing from track_devices_long initial snapshot");
    assert_eq!(tracked_long.state, DeviceState::Device);
    assert_eq!(tracked_long.transport_id, Some(tid));
    let first_snap_elapsed = track_start.elapsed();

    let idle_duration = Duration::from_millis(3500);
    let idle_start = Instant::now();
    let (short_idle, long_idle) = tokio::join!(
        tokio::time::timeout(idle_duration, short_stream.next()),
        tokio::time::timeout(idle_duration, long_stream.next()),
    );
    let idle_elapsed = idle_start.elapsed();

    assert!(
        short_idle.is_err(),
        "track_devices should stay open & idle for 3.5s, got: {:?}",
        short_idle
    );
    assert!(
        long_idle.is_err(),
        "track_devices_long should stay open & idle for 3.5s, got: {:?}",
        long_idle
    );

    println!(
        "[async][metric] client_short_connections ({} rounds x 5 cmds = {} reqs): {} ms | \
         transport_id={} parity: {} ms | track first snapshot: {} ms | idle keepalive: {} ms",
        rounds,
        rounds * 5,
        multi_elapsed.as_millis(),
        tid,
        tid_elapsed.as_millis(),
        first_snap_elapsed.as_millis(),
        idle_elapsed.as_millis()
    );
    Ok(())
}

/// Scenario 2: Native `sync:SEND` (>200 KB multi-chunk local file + async reader),
/// `stat()` size/mtime, `0o755` executable push without `chmod`, and `FAIL` frame parsing.
#[tokio::test]
async fn sync_send_large_payload_permissions_and_fail_frame(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((client, serial)) = configured_client_and_serial().await? else {
        return Ok(());
    };
    let device = client.device(&serial);

    // 266,240 bytes = 4 * 65,536 + 4,096 (5 DATA chunks, >200 KB) with NUL/CR/LF/0xFF.
    let payload_size = 4 * 65_536 + 4_096;
    let payload = deterministic_binary_payload(payload_size);
    let temp_dir = tempfile::tempdir()?;

    // (a) Local file `push` -> `stat` -> `pull`
    let local_file_path = temp_dir.path().join("payload_file.bin");
    std::fs::write(&local_file_path, &payload)?;
    let remote_file = format!("/data/local/tmp/{}.bin", unique_tag("radb_async_push_file"));
    let file_guard = RemoteFileGuard::new(client.addr(), &serial, remote_file);

    let push_file_start = Instant::now();
    device.push(&local_file_path, file_guard.path()).await?;
    let push_file_elapsed = push_file_start.elapsed();

    let file_stat = device.stat(file_guard.path()).await?;
    assert_eq!(file_stat.size as usize, payload.len());
    assert!(file_stat.mtime > 0, "pushed file mtime must be > 0");
    assert!(device.exists(file_guard.path()).await?);

    let pulled_file_path = temp_dir.path().join("pulled_file.bin");
    let pull_file_start = Instant::now();
    let pulled_file_len = device.pull(file_guard.path(), &pulled_file_path).await?;
    let pull_file_elapsed = pull_file_start.elapsed();
    assert_eq!(pulled_file_len, payload.len());
    assert_eq!(std::fs::read(&pulled_file_path)?, payload);
    file_guard.cleanup(&device).await;

    // (b) Async memory stream `push_reader_with_mtime` + `push_reader` -> `stat` -> `pull`
    let expected_mtime: u32 = 1_700_000_123;
    let remote_stream = format!(
        "/data/local/tmp/{}.bin",
        unique_tag("radb_async_push_stream")
    );
    let stream_guard = RemoteFileGuard::new(client.addr(), &serial, remote_stream);

    let push_stream_start = Instant::now();
    let written = device
        .push_reader_with_mtime(
            Cursor::new(payload.as_slice()),
            stream_guard.path(),
            0o644,
            expected_mtime,
        )
        .await?;
    let push_stream_elapsed = push_stream_start.elapsed();
    assert_eq!(written, payload.len());

    let stream_stat = device.stat(stream_guard.path()).await?;
    assert_eq!(stream_stat.size as usize, payload.len());
    assert_eq!(
        stream_stat.mtime, expected_mtime,
        "sync:SEND DONE mtime should be reflected by sync:STAT"
    );

    let pulled_stream_path = temp_dir.path().join("pulled_stream.bin");
    let pull_stream_start = Instant::now();
    let pulled_stream_len = device
        .pull(stream_guard.path(), &pulled_stream_path)
        .await?;
    let pull_stream_elapsed = pull_stream_start.elapsed();
    assert_eq!(pulled_stream_len, payload.len());
    assert_eq!(std::fs::read(&pulled_stream_path)?, payload);
    stream_guard.cleanup(&device).await;

    // Also verify `push_reader` default mtime helper.
    let small_reader_payload = b"radb_async_push_reader\0\r\n\xff";
    let remote_reader = format!(
        "/data/local/tmp/{}.bin",
        unique_tag("radb_async_push_reader")
    );
    let reader_guard = RemoteFileGuard::new(client.addr(), &serial, remote_reader);
    let reader_written = device
        .push_reader(
            Cursor::new(small_reader_payload.as_slice()),
            reader_guard.path(),
            0o644,
        )
        .await?;
    assert_eq!(reader_written, small_reader_payload.len());
    let pulled_reader_path = temp_dir.path().join("pulled_reader.bin");
    let pulled_reader_len = device
        .pull(reader_guard.path(), &pulled_reader_path)
        .await?;
    assert_eq!(pulled_reader_len, small_reader_payload.len());
    assert_eq!(std::fs::read(&pulled_reader_path)?, small_reader_payload);
    reader_guard.cleanup(&device).await;

    // (c) `push_with_mode(..., 0o755)` POSIX shell script executed directly WITHOUT `chmod`
    let script_marker = format!("RADB_ASYNC_EXEC_OK_{}", std::process::id());
    let script_content = format!("#!/system/bin/sh\necho {script_marker}\n");
    let local_script = temp_dir.path().join("exec_755.sh");
    std::fs::write(&local_script, script_content.as_bytes())?;

    let remote_script = format!("/data/local/tmp/{}.sh", unique_tag("radb_async_exec"));
    let script_guard = RemoteFileGuard::new(client.addr(), &serial, remote_script);

    let exec_written = device
        .push_with_mode(&local_script, script_guard.path(), 0o755)
        .await?;
    assert_eq!(exec_written, script_content.len());

    let script_stat = device.stat(script_guard.path()).await?;
    assert_ne!(
        script_stat.mode & 0o111,
        0,
        "push_with_mode(0o755) must set executable bits directly, got mode {:o}",
        script_stat.mode
    );

    let exec_out = device.shell_v2(script_guard.path()).await?;
    script_guard.cleanup(&device).await;
    assert_eq!(
        exec_out.exit_code,
        Some(0),
        "direct execution failed; stderr={}",
        exec_out.stderr_string_lossy()
    );
    assert!(
        exec_out.stdout_string_lossy().contains(&script_marker),
        "unexpected script stdout: {:?}",
        exec_out.stdout_string_lossy()
    );

    // (d) Native `FAIL` frame on read-only/denied path `/system/__radb_denied_test__`
    //     (both small and multi-chunk >200 KB payloads must parse into structured `AdbError`).
    let denied_err = device
        .push_reader(
            Cursor::new(b"denied".as_slice()),
            "/system/__radb_denied_test__",
            0o644,
        )
        .await
        .expect_err("pushing small payload to /system/__radb_denied_test__ must fail");
    let large_denied_err = device
        .push_reader(
            Cursor::new(payload.as_slice()),
            "/system/__radb_denied_test__",
            0o644,
        )
        .await
        .expect_err("pushing large payload to /system/__radb_denied_test__ must fail");

    for err in [&denied_err, &large_denied_err] {
        match err {
            AdbError::ProtocolError { message } => {
                assert!(
                    message.contains("sync SEND") && message.contains("failed:"),
                    "unexpected ProtocolError message for sync FAIL frame: {message}"
                );
            }
            AdbError::PermissionDenied { message } => {
                assert!(
                    !message.is_empty(),
                    "PermissionDenied message must not be empty"
                );
            }
            AdbError::CommandFailed { reason, .. } => {
                assert!(!reason.is_empty(), "CommandFailed reason must not be empty");
            }
            other => {
                panic!(
                    "expected structured AdbError from native sync FAIL frame (not raw IO/EOF), got: {:?}",
                    other
                );
            }
        }
    }

    println!(
        "[async][metric] sync:SEND/RECV {} bytes: file push {} ms ({:.1} KB/s), \
         file pull {} ms ({:.1} KB/s), stream push {} ms ({:.1} KB/s), \
         stream pull {} ms ({:.1} KB/s) | denied err: {}",
        payload.len(),
        push_file_elapsed.as_millis(),
        throughput_kbs(payload.len(), push_file_elapsed),
        pull_file_elapsed.as_millis(),
        throughput_kbs(payload.len(), pull_file_elapsed),
        push_stream_elapsed.as_millis(),
        throughput_kbs(payload.len(), push_stream_elapsed),
        pull_stream_elapsed.as_millis(),
        throughput_kbs(payload.len(), pull_stream_elapsed),
        denied_err
    );
    Ok(())
}

/// Scenario 3: `exec_bytes` and `exec_stream` raw binary integrity (no PTY `\r\n` mangling).
#[tokio::test]
async fn exec_raw_binary_stream_and_bytes() -> Result<(), Box<dyn std::error::Error>> {
    let Some((client, serial)) = configured_client_and_serial().await? else {
        return Ok(());
    };
    let device = client.device(&serial);

    let cmd = "printf 'A\\nB\\r\\nC\\0D'";
    let expected = b"A\nB\r\nC\0D";

    let bytes_start = Instant::now();
    let actual_bytes = device.exec_bytes(cmd).await?;
    let bytes_elapsed = bytes_start.elapsed();
    assert_eq!(
        actual_bytes.as_slice(),
        expected,
        "exec_bytes must preserve raw LF, CRLF, and NUL without PTY mangling"
    );

    let stream_start = Instant::now();
    let mut stream = device.exec_stream(cmd).await?;
    let mut streamed_bytes = Vec::new();
    stream.read_to_end(&mut streamed_bytes).await?;
    let stream_elapsed = stream_start.elapsed();
    assert_eq!(
        streamed_bytes.as_slice(),
        expected,
        "exec_stream must preserve raw LF, CRLF, and NUL without PTY mangling"
    );

    println!(
        "[async][metric] exec raw binary ({} bytes): exec_bytes {} ms, exec_stream {} ms",
        expected.len(),
        bytes_elapsed.as_millis(),
        stream_elapsed.as_millis()
    );
    Ok(())
}

/// Scenario 4: `shell,v2,raw:` stdout/stderr/exit demux, bidirectional `cat`,
/// `>6s` silent idle keepalive, and read-only `logcat -t 10` streaming.
#[tokio::test]
async fn shell_v2_demux_bidirectional_idle_keepalive_and_logcat(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((client, serial)) = configured_client_and_serial().await? else {
        return Ok(());
    };
    let device = client.device(&serial);

    // (a) One-shot demux: separated stdout, stderr, and non-zero exit code 37.
    let demux_start = Instant::now();
    let out = device
        .shell_v2("echo STDOUT_OK; echo STDERR_OK >&2; exit 37")
        .await?;
    let demux_elapsed = demux_start.elapsed();
    assert_eq!(out.stdout, b"STDOUT_OK\n");
    assert_eq!(out.stderr, b"STDERR_OK\n");
    assert_eq!(out.exit_code, Some(37));
    assert!(!out.success());

    // (b) Bidirectional `cat` with `write_stdin` + `close_stdin` -> `Exit(0)`.
    let cat_start = Instant::now();
    let cat_session = device.shell_v2_session("cat").await?;
    let (mut cat_reader, mut cat_writer) = cat_session.into_split();

    let read_task = tokio::spawn(async move {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit_code = None;
        while let Some(ev) = cat_reader.next_event().await? {
            match ev {
                ShellV2Event::Stdout(chunk) => stdout.extend_from_slice(&chunk),
                ShellV2Event::Stderr(chunk) => stderr.extend_from_slice(&chunk),
                ShellV2Event::Exit(code) => exit_code = Some(code),
            }
        }
        Ok::<_, AdbError>((stdout, stderr, exit_code))
    });

    cat_writer.write_stdin(b"RADB_CAT_LINE_1\n").await?;
    cat_writer.write_stdin(b"RADB_CAT_BIN_\0\xff\n").await?;
    cat_writer.close_stdin().await?;

    let (cat_stdout, cat_stderr, cat_exit) =
        tokio::time::timeout(Duration::from_secs(15), read_task)
            .await
            .expect("shell_v2 cat session timed out")??;
    let cat_elapsed = cat_start.elapsed();
    assert_eq!(cat_stdout, b"RADB_CAT_LINE_1\nRADB_CAT_BIN_\0\xff\n");
    assert!(cat_stderr.is_empty());
    assert_eq!(cat_exit, Some(0));

    // (c) `>6s` silent idle keepalive on `ShellV2Session` with reader actively awaiting.
    let idle_session = device.shell_v2_session("cat").await?;
    let (mut idle_reader, mut idle_writer) = idle_session.into_split();
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();

    let idle_reader_task = tokio::spawn(async move {
        loop {
            match idle_reader.next_event().await {
                Ok(Some(ev)) => {
                    if ev_tx.send(Ok(ev)).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    let _ = ev_tx.send(Err(err));
                    break;
                }
            }
        }
    });

    idle_writer.write_stdin(b"BEFORE_IDLE\n").await?;
    let mut before_buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while before_buf != b"BEFORE_IDLE\n" {
            match ev_rx.recv().await {
                Some(Ok(ShellV2Event::Stdout(chunk))) => before_buf.extend_from_slice(&chunk),
                other => panic!("unexpected event before idle gap: {:?}", other),
            }
        }
    })
    .await
    .expect("timed out waiting for BEFORE_IDLE");

    // Hold the session completely silent for 6.5s while reader awaits `next_event()`.
    let idle_start = Instant::now();
    let premature = tokio::time::timeout(Duration::from_millis(6500), ev_rx.recv()).await;
    let idle_elapsed = idle_start.elapsed();
    assert!(
        premature.is_err(),
        "ShellV2Session must survive >6s silent idle gap without EOF/error, got: {:?}",
        premature
    );

    idle_writer.write_stdin(b"AFTER_IDLE\n").await?;
    let mut after_buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while after_buf != b"AFTER_IDLE\n" {
            match ev_rx.recv().await {
                Some(Ok(ShellV2Event::Stdout(chunk))) => after_buf.extend_from_slice(&chunk),
                other => panic!("unexpected event after idle gap: {:?}", other),
            }
        }
    })
    .await
    .expect("timed out waiting for AFTER_IDLE");

    idle_writer.close_stdin().await?;
    let mut idle_exit = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(item) = ev_rx.recv().await {
            match item.expect("error closing idle ShellV2Session") {
                ShellV2Event::Exit(code) => idle_exit = Some(code),
                ShellV2Event::Stdout(chunk) => panic!("unexpected trailing stdout: {:?}", chunk),
                ShellV2Event::Stderr(chunk) => panic!("unexpected trailing stderr: {:?}", chunk),
            }
        }
    })
    .await
    .expect("timed out waiting for idle cat exit");
    idle_reader_task.await?;
    assert_eq!(idle_exit, Some(0));
    assert!(idle_elapsed >= Duration::from_secs(6));

    // (d) Read-only `logcat -t 10` streaming read then clean close without leaking process.
    let logcat_start = Instant::now();
    let mut logcat_session = device.shell_v2_session(["logcat", "-t", "10"]).await?;
    let mut logcat_stdout = Vec::new();
    let mut logcat_exit = None;
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(ev) = logcat_session.next_event().await? {
            match ev {
                ShellV2Event::Stdout(chunk) => logcat_stdout.extend_from_slice(&chunk),
                ShellV2Event::Stderr(_) => {}
                ShellV2Event::Exit(code) => logcat_exit = Some(code),
            }
        }
        Ok::<_, AdbError>(())
    })
    .await
    .expect("logcat -t 10 timed out")?;
    drop(logcat_session);
    let logcat_elapsed = logcat_start.elapsed();

    let logcat_text = String::from_utf8_lossy(&logcat_stdout);
    let logcat_lines = logcat_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    assert!(
        logcat_lines >= 1,
        "read-only logcat -t 10 should stream at least one line"
    );
    assert_eq!(logcat_exit, Some(0));

    println!(
        "[async][metric] shell_v2: demux {} ms | cat {} ms | idle keepalive {} ms | \
         logcat -t 10 ({} lines, {} bytes) {} ms",
        demux_elapsed.as_millis(),
        cat_elapsed.as_millis(),
        idle_elapsed.as_millis(),
        logcat_lines,
        logcat_stdout.len(),
        logcat_elapsed.as_millis()
    );
    Ok(())
}

/// Scenario 5a & 5b: Complete `forward` and `reverse` lifecycle with intra-binary mutex
/// and panic-safe RAII Drop Guards.
#[tokio::test]
async fn forward_and_reverse_full_lifecycle() -> Result<(), Box<dyn std::error::Error>> {
    let Some((client, serial)) = configured_client_and_serial().await? else {
        return Ok(());
    };
    let _table_lock = GLOBAL_PORT_LOCK.lock().await;
    let device = client.device(&serial);

    let [fwd_local_1, fwd_local_2, rev_local_1, rev_local_2] = allocate_distinct_local_ports()?;

    // --- Host-to-device `forward` lifecycle ---
    let fwd_start = Instant::now();
    let mut fwd_guard = ForwardRulesGuard::new(client.addr(), &serial, true);
    let local1 = format!("tcp:{fwd_local_1}");
    let local2 = format!("tcp:{fwd_local_2}");
    let remote1 = format!("localabstract:{}", unique_tag("radb_async_fwd1"));
    let remote2 = format!("localabstract:{}", unique_tag("radb_async_fwd2"));

    fwd_guard.track(&local1);
    device.forward(&local1, &remote1, false).await?;

    let list_after_add = device.forward_list().await?;
    assert!(
        list_after_add
            .iter()
            .any(|item| item.serial == serial && item.local == local1 && item.remote == remote1),
        "forward_list missing added rule ({local1} -> {remote1}): {:?}",
        list_after_add
    );
    let client_list = client.forward_list().await?;
    assert!(
        client_list
            .iter()
            .any(|item| item.serial == serial && item.local == local1 && item.remote == remote1),
        "client.forward_list missing added rule"
    );

    // `norebind = true` on already-bound local port must return structured error.
    let norebind_err = device
        .forward(&local1, &remote2, true)
        .await
        .expect_err("forward with norebind=true on existing local port must fail");
    assert!(
        matches!(norebind_err, AdbError::CommandFailed { .. }),
        "expected CommandFailed for norebind conflict, got: {:?}",
        norebind_err
    );

    device.forward_remove(&local1).await?;
    let list_after_remove = device.forward_list().await?;
    assert!(
        !list_after_remove.iter().any(|item| item.local == local1),
        "forward_remove failed to remove {local1}: {:?}",
        list_after_remove
    );

    // Multiple forwards -> `forward_remove_all()` leaves list empty.
    device.forward(&local1, &remote1, false).await?;
    fwd_guard.track(&local2);
    device.forward(&local2, &remote2, false).await?;
    let list_multi = device.forward_list().await?;
    assert!(list_multi.iter().any(|item| item.local == local1));
    assert!(list_multi.iter().any(|item| item.local == local2));

    device.forward_remove_all().await?;
    let list_after_clear = device.forward_list().await?;
    assert!(
        list_after_clear.is_empty(),
        "forward_remove_all should leave forward list empty, got: {:?}",
        list_after_clear
    );
    fwd_guard.disarm();
    let fwd_elapsed = fwd_start.elapsed();

    // --- Device-to-host `reverse` lifecycle ---
    let rev_start = Instant::now();
    let mut rev_guard = ReverseRulesGuard::new(client.addr(), &serial, true);
    let rev_remote1 = format!("localabstract:{}", unique_tag("radb_async_rev1"));
    let rev_remote2 = format!("localabstract:{}", unique_tag("radb_async_rev2"));
    let rev_host1 = format!("tcp:{rev_local_1}");
    let rev_host2 = format!("tcp:{rev_local_2}");

    rev_guard.track(&rev_remote1);
    device.reverse(&rev_remote1, &rev_host1, false).await?;

    let rev_list_1 = device.reverse_list().await?;
    assert!(
        rev_list_1
            .iter()
            .any(|item| item.remote == rev_remote1 && item.local == rev_host1),
        "reverse_list missing added rule ({rev_remote1} -> {rev_host1}): {:?}",
        rev_list_1
    );

    let rev_norebind_err = device
        .reverse(&rev_remote1, &rev_host2, true)
        .await
        .expect_err("reverse with norebind=true on existing remote spec must fail");
    assert!(
        matches!(rev_norebind_err, AdbError::CommandFailed { .. }),
        "expected CommandFailed for reverse norebind conflict, got: {:?}",
        rev_norebind_err
    );

    device.reverse_remove(&rev_remote1).await?;
    let rev_list_after_remove = device.reverse_list().await?;
    assert!(
        !rev_list_after_remove
            .iter()
            .any(|item| item.remote == rev_remote1),
        "reverse_remove failed to remove {rev_remote1}: {:?}",
        rev_list_after_remove
    );

    // Multiple reverses -> `reverse_remove_all()` leaves list empty.
    device.reverse(&rev_remote1, &rev_host1, false).await?;
    rev_guard.track(&rev_remote2);
    device.reverse(&rev_remote2, &rev_host2, false).await?;
    let rev_list_multi = device.reverse_list().await?;
    assert!(rev_list_multi
        .iter()
        .any(|item| item.remote == rev_remote1 && item.local == rev_host1));
    assert!(rev_list_multi
        .iter()
        .any(|item| item.remote == rev_remote2 && item.local == rev_host2));

    device.reverse_remove_all().await?;
    let rev_list_after_clear = device.reverse_list().await?;
    assert!(
        rev_list_after_clear.is_empty(),
        "reverse_remove_all should leave reverse list empty, got: {:?}",
        rev_list_after_clear
    );
    rev_guard.disarm();
    let rev_elapsed = rev_start.elapsed();

    println!(
        "[async][metric] forward lifecycle: {} ms | reverse lifecycle: {} ms",
        fwd_elapsed.as_millis(),
        rev_elapsed.as_millis()
    );
    Ok(())
}

/// Spawn a local one-shot echo server on `127.0.0.1:0` that reads `expected_len` bytes
/// from a single accepted connection and writes back `b"ECHO:"` followed by the received bytes.
async fn spawn_local_echo_server(
    expected_len: usize,
) -> Result<(u16, tokio::task::JoinHandle<std::io::Result<()>>), Box<dyn std::error::Error>> {
    let listener = AsyncTcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut buf = vec![0_u8; expected_len];
        socket.read_exact(&mut buf).await?;
        socket.write_all(b"ECHO:").await?;
        socket.write_all(&buf).await?;
        socket.flush().await?;
        socket.shutdown().await?;
        Ok(())
    });
    Ok((port, task))
}

/// Scenario 5c: `create_connection` for `Tcp`, `LocalAbstract`, and `LocalFilesystem`
/// (both negative structured `AdbError` when unlistening and positive connected roundtrips).
#[tokio::test]
async fn create_connection_endpoints_negative_and_roundtrip(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((client, serial)) = configured_client_and_serial().await? else {
        return Ok(());
    };
    let _table_lock = GLOBAL_PORT_LOCK.lock().await;
    let device = client.device(&serial);

    let neg_start = Instant::now();
    // 1. Unlistening TCP port must return structured `AdbError` promptly (no hang / panic).
    let [unused_tcp_port] = allocate_distinct_local_ports()?;
    let tcp_err = tokio::time::timeout(
        Duration::from_secs(5),
        device.create_connection(NetworkEndpoint::Tcp(unused_tcp_port)),
    )
    .await
    .expect("unlistening Tcp create_connection hung")
    .expect_err("unlistening Tcp endpoint must return error");
    assert!(
        matches!(
            tcp_err,
            AdbError::CommandFailed { .. } | AdbError::ProtocolError { .. }
        ),
        "expected structured AdbError for unlistening Tcp, got: {:?}",
        tcp_err
    );

    // 2. Unlistening LocalAbstract socket must return structured `AdbError`.
    let missing_abstract = unique_tag("radb_async_absent_abs");
    let abs_err = tokio::time::timeout(
        Duration::from_secs(5),
        device.create_connection(NetworkEndpoint::LocalAbstract(missing_abstract)),
    )
    .await
    .expect("unlistening LocalAbstract create_connection hung")
    .expect_err("unlistening LocalAbstract endpoint must return error");
    assert!(
        matches!(
            abs_err,
            AdbError::CommandFailed { .. } | AdbError::ProtocolError { .. }
        ),
        "expected structured AdbError for unlistening LocalAbstract, got: {:?}",
        abs_err
    );

    // 3. Unlistening LocalFilesystem socket must return structured `AdbError`.
    let missing_fs = format!(
        "/data/local/tmp/{}.sock",
        unique_tag("radb_async_absent_fs")
    );
    let fs_err = tokio::time::timeout(
        Duration::from_secs(5),
        device.create_connection(NetworkEndpoint::LocalFilesystem(missing_fs)),
    )
    .await
    .expect("unlistening LocalFilesystem create_connection hung")
    .expect_err("unlistening LocalFilesystem endpoint must return error");
    assert!(
        matches!(
            fs_err,
            AdbError::CommandFailed { .. } | AdbError::ProtocolError { .. }
        ),
        "expected structured AdbError for unlistening LocalFilesystem, got: {:?}",
        fs_err
    );
    let neg_elapsed = neg_start.elapsed();

    // 4. Positive connected bidirectional roundtrip for `NetworkEndpoint::LocalAbstract`
    //    via `reverse` to a host `TcpListener` (zero device shell background processes).
    let abs_rt_start = Instant::now();
    let abs_ping = b"RADB_ASYNC_LOCALABSTRACT_PING\n";
    let (abs_host_port, abs_echo_task) = spawn_local_echo_server(abs_ping.len()).await?;
    let abs_name = unique_tag("radb_async_conn_abs");
    let abs_remote_spec = format!("localabstract:{abs_name}");
    let abs_local_spec = format!("tcp:{abs_host_port}");

    let mut abs_rev_guard = ReverseRulesGuard::new(client.addr(), &serial, false);
    abs_rev_guard.track(&abs_remote_spec);
    device
        .reverse(&abs_remote_spec, &abs_local_spec, false)
        .await?;

    let mut abs_stream = device
        .create_connection(NetworkEndpoint::LocalAbstract(abs_name))
        .await?;
    abs_stream.write_all(abs_ping).await?;
    abs_stream.flush().await?;
    let mut abs_expected = b"ECHO:".to_vec();
    abs_expected.extend_from_slice(abs_ping);
    let mut abs_actual = vec![0_u8; abs_expected.len()];
    tokio::time::timeout(
        Duration::from_secs(5),
        abs_stream.read_exact(&mut abs_actual),
    )
    .await
    .expect("timed out reading LocalAbstract roundtrip echo")?;
    assert_eq!(abs_actual, abs_expected);
    drop(abs_stream);
    tokio::time::timeout(Duration::from_secs(5), abs_echo_task)
        .await
        .expect("LocalAbstract echo server timed out")??;
    device.reverse_remove(&abs_remote_spec).await?;
    abs_rev_guard.disarm();
    let abs_rt_elapsed = abs_rt_start.elapsed();

    // 5. Positive connected bidirectional roundtrip for `NetworkEndpoint::Tcp`
    //    via `reverse` on a dedicated high device TCP port to a host `TcpListener`.
    let tcp_rt_start = Instant::now();
    let tcp_ping = b"RADB_ASYNC_TCP_PING\n";
    let (tcp_host_port, tcp_echo_task) = spawn_local_echo_server(tcp_ping.len()).await?;
    let tcp_local_spec = format!("tcp:{tcp_host_port}");

    let mut tcp_rev_guard = ReverseRulesGuard::new(client.addr(), &serial, false);
    let mut bound_dev_port = None;
    for candidate in 41_210_u16..41_230_u16 {
        let remote_spec = format!("tcp:{candidate}");
        if device
            .reverse(&remote_spec, &tcp_local_spec, true)
            .await
            .is_ok()
        {
            tcp_rev_guard.track(&remote_spec);
            bound_dev_port = Some((candidate, remote_spec));
            break;
        }
    }
    let (dev_port, tcp_remote_spec) =
        bound_dev_port.expect("failed to bind a free high device TCP port for reverse roundtrip");

    let mut tcp_stream = device
        .create_connection(NetworkEndpoint::Tcp(dev_port))
        .await?;
    tcp_stream.write_all(tcp_ping).await?;
    tcp_stream.flush().await?;
    let mut tcp_expected = b"ECHO:".to_vec();
    tcp_expected.extend_from_slice(tcp_ping);
    let mut tcp_actual = vec![0_u8; tcp_expected.len()];
    tokio::time::timeout(
        Duration::from_secs(5),
        tcp_stream.read_exact(&mut tcp_actual),
    )
    .await
    .expect("timed out reading Tcp roundtrip echo")?;
    assert_eq!(tcp_actual, tcp_expected);
    drop(tcp_stream);
    tokio::time::timeout(Duration::from_secs(5), tcp_echo_task)
        .await
        .expect("Tcp echo server timed out")??;
    device.reverse_remove(&tcp_remote_spec).await?;
    tcp_rev_guard.disarm();
    let tcp_rt_elapsed = tcp_rt_start.elapsed();

    // 6. Positive connected read-only check for `NetworkEndpoint::LocalFilesystem`
    //    against stock AOSP `/dev/socket/prng_seeder` (Android 15 SELinux prevents
    //    creating Unix socket files in `/data/local/tmp`, while `/dev/socket/prng_seeder`
    //    streams read-only entropy bytes and closes cleanly).
    let fs_rt_start = Instant::now();
    let mut fs_stream = device
        .create_connection(NetworkEndpoint::LocalFilesystem(
            "/dev/socket/prng_seeder".into(),
        ))
        .await?;
    let mut entropy = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), fs_stream.read_to_end(&mut entropy))
        .await
        .expect("timed out reading LocalFilesystem /dev/socket/prng_seeder")?;
    drop(fs_stream);
    assert!(
        entropy.len() >= 16,
        "expected read-only entropy bytes from /dev/socket/prng_seeder, got {} bytes",
        entropy.len()
    );
    let fs_rt_elapsed = fs_rt_start.elapsed();

    println!(
        "[async][metric] create_connection: 3x negative {} ms | LocalAbstract roundtrip {} ms | \
         Tcp(port={}) roundtrip {} ms | LocalFilesystem(/dev/socket/prng_seeder, {} bytes) {} ms | \
         errs=({} | {} | {})",
        neg_elapsed.as_millis(),
        abs_rt_elapsed.as_millis(),
        dev_port,
        tcp_rt_elapsed.as_millis(),
        entropy.len(),
        fs_rt_elapsed.as_millis(),
        tcp_err,
        abs_err,
        fs_err
    );
    Ok(())
}
