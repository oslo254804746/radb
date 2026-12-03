#![cfg(feature = "blocking")]

use radb::beans::{DeviceState, NetworkEndpoint, NetworkType};
use radb::blocking::{AdbClient, AdbDevice, ShellV2Session};
use radb::{AdbError, ShellV2Event, DEFAULT_ADB_ADDR};
use std::io::{Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Serializes tests that mutate/clear device-wide `forward` / `reverse` rules
/// (such as `forward_remove_all` and `reverse_remove_all`) within this test binary.
static NET_RULE_LOCK: Mutex<()> = Mutex::new(());
static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_tag(label: &str) -> String {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("radb_blk_{}_{}_{}", label, std::process::id(), seq)
}

fn remote_tmp_path(label: &str, ext: &str) -> String {
    format!("/data/local/tmp/{}.{}", unique_tag(label), ext)
}

fn unique_device_tcp_port(offset: u16) -> u16 {
    44_000 + (std::process::id() % 500) as u16 + offset
}

fn configured_serial() -> Option<String> {
    std::env::var("RADB_TEST_SERIAL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Connects directly to `127.0.0.1:5037` without spawning external `adb` when the
/// local ADB server is already running. Returns `Ok(None)` when `RADB_TEST_SERIAL`
/// is unset or empty.
fn configured_client() -> Result<Option<(AdbClient, String)>, Box<dyn std::error::Error>> {
    let Some(serial) = configured_serial() else {
        return Ok(None);
    };
    let connect_timeout = Duration::from_secs(5);
    let client = match AdbClient::connect_with_timeout(DEFAULT_ADB_ADDR, connect_timeout) {
        Ok(client) => client,
        Err(first_err) => {
            radb::utils::start_adb_server_result().map_err(|_| first_err)?;
            thread::sleep(Duration::from_millis(500));
            AdbClient::connect_with_timeout(DEFAULT_ADB_ADDR, connect_timeout)?
        }
    };
    Ok(Some((client, serial)))
}

fn configured_device() -> Result<Option<AdbDevice>, Box<dyn std::error::Error>> {
    let Some((client, serial)) = configured_client()? else {
        return Ok(None);
    };
    Ok(Some(client.device(serial)))
}

/// Synchronous RAII guard that removes a single temporary file under `/data/local/tmp/radb_blk_*`
/// even if assertions panic.
struct RemoteFileGuard {
    device: AdbDevice,
    path: String,
}

impl RemoteFileGuard {
    fn new(device: AdbDevice, path: String) -> Self {
        assert!(
            path.starts_with("/data/local/tmp/radb_blk_"),
            "refusing to guard non-test remote path: {path}"
        );
        Self { device, path }
    }

    fn path(&self) -> &str {
        &self.path
    }
}

impl Drop for RemoteFileGuard {
    fn drop(&mut self) {
        let _ = self.device.remove(&self.path);
    }
}

/// Synchronous RAII guard that removes every tracked `forward` rule on drop.
struct ForwardRuleGuard {
    device: AdbDevice,
    locals: Vec<String>,
}

impl ForwardRuleGuard {
    fn new(device: AdbDevice) -> Self {
        Self {
            device,
            locals: Vec::new(),
        }
    }

    fn track(&mut self, local: String) {
        self.locals.push(local);
    }

    fn disarm(&mut self, local: &str) {
        self.locals.retain(|item| item != local);
    }

    fn disarm_all(&mut self) {
        self.locals.clear();
    }
}

impl Drop for ForwardRuleGuard {
    fn drop(&mut self) {
        for local in &self.locals {
            let _ = self.device.forward_remove(local);
        }
    }
}

/// Synchronous RAII guard that removes every tracked `reverse` rule on drop.
struct ReverseRuleGuard {
    device: AdbDevice,
    remotes: Vec<String>,
}

impl ReverseRuleGuard {
    fn new(device: AdbDevice) -> Self {
        Self {
            device,
            remotes: Vec::new(),
        }
    }

    fn track(&mut self, remote: String) {
        self.remotes.push(remote);
    }

    fn disarm(&mut self, remote: &str) {
        self.remotes.retain(|item| item != remote);
    }

    fn disarm_all(&mut self) {
        self.remotes.clear();
    }
}

impl Drop for ReverseRuleGuard {
    fn drop(&mut self) {
        for remote in &self.remotes {
            let _ = self.device.reverse_remove(remote);
        }
    }
}

/// Ephemeral single-connection host TCP echo responder backed by an RAII `Drop` guard
/// so `create_connection` roundtrips never leak background threads or sockets.
struct HostEchoServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<Result<(), String>>>,
}

impl HostEchoServer {
    fn start(
        expected_req: &'static [u8],
        reply: &'static [u8],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || -> Result<(), String> {
            let (mut stream, _) = listener
                .accept()
                .map_err(|e| format!("host echo accept failed: {e}"))?;
            if stop_flag.load(Ordering::SeqCst) {
                return Ok(());
            }
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .map_err(|e| format!("set_read_timeout failed: {e}"))?;
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .map_err(|e| format!("set_write_timeout failed: {e}"))?;

            let mut req_buf = vec![0_u8; expected_req.len()];
            stream
                .read_exact(&mut req_buf)
                .map_err(|e| format!("host echo read_exact failed: {e}"))?;
            if req_buf != expected_req {
                return Err(format!(
                    "host echo request mismatch: expected {:?}, got {:?}",
                    expected_req, req_buf
                ));
            }
            stream
                .write_all(reply)
                .map_err(|e| format!("host echo write_all failed: {e}"))?;
            stream
                .flush()
                .map_err(|e| format!("host echo flush failed: {e}"))?;
            Ok(())
        });

        Ok(Self {
            port,
            stop,
            handle: Some(handle),
        })
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn finish(mut self) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(handle) = self.handle.take() {
            match handle.join() {
                Ok(Ok(())) => Ok(()),
                Ok(Err(msg)) => Err(msg.into()),
                Err(_) => Err("host echo server thread panicked".into()),
            }
        } else {
            Ok(())
        }
    }
}

impl Drop for HostEchoServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            let _ = handle.join();
        }
    }
}

fn build_binary_payload(size: usize) -> Vec<u8> {
    let mut data = vec![0_u8; size];
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for byte in &mut data {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = (state & 0xff) as u8;
    }

    let edge_pattern: &[u8] = &[
        0x00, b'\r', b'\n', b'\n', b'\r', 0xff, 0x1a, 0x00, 0xfe, 0x7f, 0x80, 0x01,
    ];
    if data.len() >= edge_pattern.len() {
        data[..edge_pattern.len()].copy_from_slice(edge_pattern);
    }
    // Also place binary edge bytes directly across the 64 KiB sync DATA chunk boundary.
    let boundary_start = 65_530;
    if data.len() >= boundary_start + edge_pattern.len() {
        data[boundary_start..boundary_start + edge_pattern.len()].copy_from_slice(edge_pattern);
    }
    if data.len() >= edge_pattern.len() * 2 {
        let tail = data.len() - edge_pattern.len();
        data[tail..].copy_from_slice(edge_pattern);
    }
    data
}

fn kib_per_sec(bytes: usize, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64().max(1e-6);
    (bytes as f64 / 1024.0) / secs
}

#[test]
fn push_pull_round_trip_skips_without_radb_test_serial() -> Result<(), Box<dyn std::error::Error>> {
    let Some(device) = configured_device()? else {
        return Ok(());
    };

    let mut local = tempfile::NamedTempFile::new()?;
    let expected = b"radb\0binary\xffroundtrip\n".to_vec();
    local.write_all(&expected)?;
    local.flush()?;

    let remote_guard = RemoteFileGuard::new(device.clone(), remote_tmp_path("roundtrip", "bin"));
    let pulled_dir = tempfile::tempdir()?;
    let pulled_path = pulled_dir.path().join("pulled.bin");

    let start = Instant::now();
    device.push(local.path(), remote_guard.path())?;
    let pulled_size = device.pull(remote_guard.path(), &pulled_path)?;
    let actual = std::fs::read(&pulled_path)?;
    let elapsed = start.elapsed();

    assert_eq!(pulled_size, expected.len());
    assert_eq!(actual, expected);
    println!(
        "[blocking] push_pull_round_trip: {} bytes in {} ms",
        expected.len(),
        elapsed.as_millis()
    );
    Ok(())
}

#[test]
fn screenshot_skips_without_radb_test_serial() -> Result<(), Box<dyn std::error::Error>> {
    let Some(device) = configured_device()? else {
        return Ok(());
    };

    let start = Instant::now();
    let png = device.screenshot()?;
    let elapsed = start.elapsed();

    assert!(
        png.starts_with(b"\x89PNG\r\n\x1a\n"),
        "screenshot must begin with PNG signature"
    );
    assert!(
        png.windows(4).any(|w| w == b"IEND"),
        "screenshot must contain PNG IEND chunk"
    );
    assert!(
        png.ends_with(b"\x00\x00\x00\x00IEND\xaeB\x60\x82"),
        "screenshot must terminate cleanly at PNG IEND chunk without trailing stderr noise"
    );
    assert!(
        png.len() > 1024,
        "unexpectedly small PNG: {} bytes",
        png.len()
    );
    println!(
        "[blocking] screenshot(): {:.1} KiB in {} ms ({:.1} KiB/s)",
        png.len() as f64 / 1024.0,
        elapsed.as_millis(),
        kib_per_sec(png.len(), elapsed)
    );

    #[cfg(feature = "image")]
    {
        let img_start = Instant::now();
        let img = device.screenshot_image()?;
        let img_elapsed = img_start.elapsed();
        let (w, h) = img.dimensions();
        assert!(w > 0 && h > 0, "decoded screenshot dimensions must be > 0");
        println!(
            "[blocking] screenshot_image(): {}x{} decoded in {} ms",
            w,
            h,
            img_elapsed.as_millis()
        );
    }

    Ok(())
}

#[test]
fn blocking_client_repeated_calls_and_transport_id_routing(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((client, serial)) = configured_client()? else {
        return Ok(());
    };

    let start = Instant::now();

    // Repeated host:version calls on the exact same blocking::AdbClient must not EOF.
    let first_ver = client.server_version()?;
    let parsed_ver: u32 = first_ver.parse()?;
    assert!(parsed_ver > 0, "server version must be positive");
    for _ in 0..4 {
        assert_eq!(client.server_version()?, first_ver);
    }

    // Repeated devices() calls.
    let short_a = client.devices()?;
    let short_b = client.devices()?;
    let short_entry = short_a
        .iter()
        .find(|d| d.serial == serial)
        .ok_or("configured device missing from devices()")?;
    assert_eq!(short_entry.state, DeviceState::Device);
    assert!(short_entry.state.is_online());
    assert!(short_b
        .iter()
        .any(|d| d.serial == serial && d.state == DeviceState::Device));

    // Repeated devices_long() calls with metadata + u64 transport_id validation.
    let long_a = client.devices_long()?;
    let long_b = client.devices_long()?;
    let long_entry = long_a
        .iter()
        .find(|d| d.serial == serial)
        .ok_or("configured device missing from devices_long()")?;
    assert_eq!(long_entry.state, DeviceState::Device);
    assert!(
        long_entry.model.as_deref().is_some_and(|s| !s.is_empty()),
        "devices_long() must include non-empty model"
    );
    assert!(
        long_entry.product.as_deref().is_some_and(|s| !s.is_empty()),
        "devices_long() must include non-empty product"
    );
    assert!(
        long_entry.device.as_deref().is_some_and(|s| !s.is_empty()),
        "devices_long() must include non-empty device"
    );
    let tid: u64 = long_entry
        .transport_id
        .ok_or("devices_long() missing transport_id")?;
    assert!(tid > 0, "transport_id must be > 0");
    assert!(long_b
        .iter()
        .any(|d| d.serial == serial && d.transport_id == Some(tid)));

    // list_devices() and list_devices_long() on the same client.
    let listed_short = client.list_devices()?;
    let listed_short_dev = listed_short
        .iter()
        .find(|d| d.serial.as_deref() == Some(serial.as_str()))
        .ok_or("configured device missing from list_devices()")?;
    assert_eq!(listed_short_dev.state, Some(DeviceState::Device));

    let listed_long = client.list_devices_long()?;
    let listed_long_dev = listed_long
        .iter()
        .find(|d| d.serial.as_deref() == Some(serial.as_str()))
        .ok_or("configured device missing from list_devices_long()")?;
    assert_eq!(listed_long_dev.state, Some(DeviceState::Device));
    assert_eq!(listed_long_dev.transport_id, Some(tid));
    assert_eq!(
        listed_long_dev.properties.get("model"),
        long_entry.model.as_ref()
    );
    assert_eq!(
        listed_long_dev.properties.get("product"),
        long_entry.product.as_ref()
    );
    assert_eq!(
        listed_long_dev.properties.get("device"),
        long_entry.device.as_ref()
    );

    // Additional host call on same client to confirm zero persistent-socket EOF.
    let _ = client.forward_list()?;

    // Parity between client.device(&serial) and client.device_by_transport_id(tid).
    let by_serial = client.device(&serial);
    let by_tid = client.device_by_transport_id(tid);

    assert_eq!(by_serial.get_state()?, "device");
    assert_eq!(by_tid.get_state()?, "device");
    assert_eq!(by_serial.get_serialno()?, serial);
    assert_eq!(by_tid.get_serialno()?, serial);

    let features_serial = by_serial.get_features()?;
    let features_tid = by_tid.get_features()?;
    assert!(!features_serial.is_empty());
    assert_eq!(features_serial, features_tid);

    let model_serial = by_serial.get_device_model()?;
    let model_tid = by_tid.get_device_model()?;
    assert!(!model_serial.is_empty());
    assert_eq!(model_serial, model_tid);

    let rel_serial = by_serial.get_android_version()?;
    let rel_tid = by_tid.get_android_version()?;
    assert!(!rel_serial.is_empty());
    assert_eq!(rel_serial, rel_tid);

    let sdk_serial = by_serial.get_sdk_version()?;
    let sdk_tid = by_tid.get_sdk_version()?;
    assert!(!sdk_serial.is_empty());
    assert_eq!(sdk_serial, sdk_tid);

    let v2_serial = by_serial.shell_v2("echo transport_id_parity_ok")?;
    let v2_tid = by_tid.shell_v2("echo transport_id_parity_ok")?;
    assert_eq!(v2_serial.exit_code, Some(0));
    assert_eq!(v2_tid.exit_code, Some(0));
    assert_eq!(v2_serial.stdout, b"transport_id_parity_ok\n");
    assert_eq!(v2_tid.stdout, v2_serial.stdout);

    let elapsed = start.elapsed();
    println!(
        "[blocking] client repeated calls & transport_id={} parity: adb_ver={}, android={} (sdk {}), elapsed={} ms",
        tid,
        first_ver,
        rel_serial,
        sdk_serial,
        elapsed.as_millis()
    );
    Ok(())
}

#[test]
fn blocking_native_sync_send_large_payload_mode_0755_and_fail_frame(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(device) = configured_device()? else {
        return Ok(());
    };

    // ~257.3 KiB payload spanning five 64 KiB sync DATA frames.
    let payload = build_binary_payload(262_144 + 1_337);
    let pulled_dir = tempfile::tempdir()?;

    // 1. File push() + stat() + pull() byte-for-byte verification.
    let mut local_file = tempfile::NamedTempFile::new()?;
    local_file.write_all(&payload)?;
    local_file.flush()?;
    let push_guard = RemoteFileGuard::new(device.clone(), remote_tmp_path("sync_push", "bin"));

    let t_push = Instant::now();
    device.push(local_file.path(), push_guard.path())?;
    let push_elapsed = t_push.elapsed();

    let push_stat = device.stat(push_guard.path())?;
    assert_eq!(push_stat.size as usize, payload.len());
    assert!(device.exists(push_guard.path())?);

    let pulled_push_path = pulled_dir.path().join("pulled_push.bin");
    let t_pull = Instant::now();
    let pulled_push_len = device.pull(push_guard.path(), &pulled_push_path)?;
    let pull_elapsed = t_pull.elapsed();
    assert_eq!(pulled_push_len, payload.len());
    assert_eq!(std::fs::read(&pulled_push_path)?, payload);

    println!(
        "[blocking] sync push {} bytes in {} ms ({:.1} KiB/s), pull in {} ms ({:.1} KiB/s)",
        payload.len(),
        push_elapsed.as_millis(),
        kib_per_sec(payload.len(), push_elapsed),
        pull_elapsed.as_millis(),
        kib_per_sec(payload.len(), pull_elapsed)
    );

    // 2. push_reader() + stat() + pull().
    let reader_guard = RemoteFileGuard::new(device.clone(), remote_tmp_path("sync_reader", "bin"));
    let t_reader = Instant::now();
    let reader_written = device.push_reader(Cursor::new(&payload), reader_guard.path(), 0o644)?;
    let reader_elapsed = t_reader.elapsed();
    assert_eq!(reader_written, payload.len());

    let reader_stat = device.stat(reader_guard.path())?;
    assert_eq!(reader_stat.size as usize, payload.len());

    let pulled_reader_path = pulled_dir.path().join("pulled_reader.bin");
    let pulled_reader_len = device.pull(reader_guard.path(), &pulled_reader_path)?;
    assert_eq!(pulled_reader_len, payload.len());
    assert_eq!(std::fs::read(&pulled_reader_path)?, payload);

    // 3. push_reader_with_mtime() + stat() size & mtime verification + pull().
    let target_mtime: u32 = 1_700_000_123;
    let mtime_guard = RemoteFileGuard::new(device.clone(), remote_tmp_path("sync_mtime", "bin"));
    let t_mtime = Instant::now();
    let mtime_written = device.push_reader_with_mtime(
        Cursor::new(&payload),
        mtime_guard.path(),
        0o644,
        target_mtime,
    )?;
    let mtime_elapsed = t_mtime.elapsed();
    assert_eq!(mtime_written, payload.len());

    let mtime_stat = device.stat(mtime_guard.path())?;
    assert_eq!(mtime_stat.size as usize, payload.len());
    assert_eq!(
        mtime_stat.mtime, target_mtime,
        "sync:STAT mtime should match DONE mtime sent by push_reader_with_mtime"
    );

    let pulled_mtime_path = pulled_dir.path().join("pulled_mtime.bin");
    let pulled_mtime_len = device.pull(mtime_guard.path(), &pulled_mtime_path)?;
    assert_eq!(pulled_mtime_len, payload.len());
    assert_eq!(std::fs::read(&pulled_mtime_path)?, payload);

    println!(
        "[blocking] sync push_reader {} ms ({:.1} KiB/s), push_reader_with_mtime {} ms ({:.1} KiB/s)",
        reader_elapsed.as_millis(),
        kib_per_sec(payload.len(), reader_elapsed),
        mtime_elapsed.as_millis(),
        kib_per_sec(payload.len(), mtime_elapsed)
    );

    // 4. push_with_mode(..., 0o755) executable script run directly via shell_v2 without chmod.
    let mut script_file = tempfile::NamedTempFile::new()?;
    script_file.write_all(b"#!/system/bin/sh\necho RADB_BLK_EXEC_0755_OK\n")?;
    script_file.flush()?;
    let script_guard = RemoteFileGuard::new(device.clone(), remote_tmp_path("exec_script", "sh"));

    let script_written = device.push_with_mode(script_file.path(), script_guard.path(), 0o755)?;
    assert!(script_written > 0);

    let script_stat = device.stat(script_guard.path())?;
    assert_ne!(
        script_stat.mode & 0o111,
        0,
        "expected executable mode bits after push_with_mode(0o755), got {:o}",
        script_stat.mode
    );

    let script_out = device.shell_v2(script_guard.path())?;
    assert_eq!(script_out.exit_code, Some(0));
    assert_eq!(
        script_out.stdout_string_lossy().trim(),
        "RADB_BLK_EXEC_0755_OK"
    );
    assert!(
        script_out.stderr.is_empty(),
        "unexpected stderr running 0o755 script: {}",
        script_out.stderr_string_lossy()
    );

    // 5. Push to read-only /system path returns structured AdbError from native FAIL frame
    //    (tested for both small and multi-chunk payloads).
    let denied_small = device
        .push_reader(
            Cursor::new(b"denied_test_payload"),
            "/system/__radb_denied_test__",
            0o644,
        )
        .expect_err("pushing small payload to /system/__radb_denied_test__ must fail");
    assert!(
        matches!(denied_small, AdbError::ProtocolError { .. }),
        "expected ProtocolError from native sync FAIL frame, got: {:?}",
        denied_small
    );

    let denied_large = device
        .push_reader(Cursor::new(&payload), "/system/__radb_denied_test__", 0o644)
        .expect_err("pushing >200KB payload to /system/__radb_denied_test__ must fail");
    assert!(
        matches!(denied_large, AdbError::ProtocolError { .. }),
        "expected ProtocolError from native sync FAIL frame on large denied push, got: {:?}",
        denied_large
    );
    println!(
        "[blocking] sync FAIL frame on /system path -> small={}, large={}",
        denied_small, denied_large
    );

    Ok(())
}

#[test]
fn blocking_exec_bytes_and_exec_stream_preserve_raw_binary(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(device) = configured_device()? else {
        return Ok(());
    };

    let cmd = "printf 'A\\nB\\r\\nC\\0D'";
    let expected = b"A\nB\r\nC\0D";

    let t_bytes = Instant::now();
    let bytes = device.exec_bytes(cmd)?;
    let bytes_elapsed = t_bytes.elapsed();
    assert_eq!(
        bytes.as_slice(),
        expected,
        "exec_bytes must preserve raw LF, CRLF, and NUL bytes without mangling"
    );

    let t_stream = Instant::now();
    let mut stream = device.exec_stream(cmd)?;
    let mut streamed = Vec::new();
    stream.read_to_end(&mut streamed)?;
    let stream_elapsed = t_stream.elapsed();
    assert_eq!(
        streamed.as_slice(),
        expected,
        "exec_stream must preserve raw LF, CRLF, and NUL bytes without mangling"
    );

    println!(
        "[blocking] exec_bytes {} ms, exec_stream {} ms ({} exact bytes)",
        bytes_elapsed.as_millis(),
        stream_elapsed.as_millis(),
        expected.len()
    );
    Ok(())
}

#[test]
fn blocking_shell_v2_oneshot_interactive_idle_keepalive_and_logcat(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(device) = configured_device()? else {
        return Ok(());
    };

    // 1. One-shot shell_v2 separates stdout, stderr, and non-zero exit code.
    let t_oneshot = Instant::now();
    let out = device.shell_v2("echo STDOUT_OK; echo STDERR_OK >&2; exit 37")?;
    let oneshot_elapsed = t_oneshot.elapsed();
    assert_eq!(out.stdout_string_lossy().trim(), "STDOUT_OK");
    assert_eq!(out.stderr_string_lossy().trim(), "STDERR_OK");
    assert!(!out.stdout_string_lossy().contains("STDERR_OK"));
    assert!(!out.stderr_string_lossy().contains("STDOUT_OK"));
    assert_eq!(out.exit_code, Some(37));
    assert!(!out.success());

    // 2. Interactive BlockingShellV2Session with `cat` (write_stdin + close_stdin -> Exit(0)).
    let t_cat = Instant::now();
    let mut cat_session: ShellV2Session = device.shell_v2_session("cat")?;
    let msg1 = b"radb_blk_cat_line_1\n";
    cat_session.write_stdin(msg1)?;

    let mut received1 = Vec::new();
    while received1.len() < msg1.len() {
        match cat_session.next_event()? {
            Some(ShellV2Event::Stdout(chunk)) => received1.extend_from_slice(&chunk),
            Some(ShellV2Event::Stderr(chunk)) => {
                return Err(format!(
                    "unexpected stderr from cat: {}",
                    String::from_utf8_lossy(&chunk)
                )
                .into());
            }
            Some(ShellV2Event::Exit(code)) => {
                return Err(format!("cat exited prematurely with code {code}").into());
            }
            None => return Err("unexpected EOF while waiting for cat echo".into()),
        }
    }
    assert_eq!(received1.as_slice(), msg1);

    let msg2 = b"radb_blk_cat_line_2\n";
    cat_session.write_stdin(msg2)?;
    cat_session.close_stdin()?;

    let mut received2 = Vec::new();
    let mut cat_exit = None;
    while let Some(event) = cat_session.next_event()? {
        match event {
            ShellV2Event::Stdout(chunk) => received2.extend_from_slice(&chunk),
            ShellV2Event::Stderr(chunk) => {
                return Err(format!(
                    "unexpected stderr from cat after close_stdin: {}",
                    String::from_utf8_lossy(&chunk)
                )
                .into());
            }
            ShellV2Event::Exit(code) => cat_exit = Some(code),
        }
    }
    let cat_elapsed = t_cat.elapsed();
    assert_eq!(received2.as_slice(), msg2);
    assert_eq!(cat_exit, Some(0));

    // 3. >6s silent idle keepalive on BlockingShellV2Session without socket read timeout.
    let mut idle_session = device.shell_v2_session("echo IDLE_BEFORE; sleep 7; echo IDLE_AFTER")?;
    let mut before_buf = Vec::new();
    while !before_buf.windows(11).any(|w| w == b"IDLE_BEFORE") {
        match idle_session.next_event()? {
            Some(ShellV2Event::Stdout(chunk)) => before_buf.extend_from_slice(&chunk),
            Some(ShellV2Event::Stderr(chunk)) => {
                return Err(format!(
                    "unexpected stderr during idle test: {}",
                    String::from_utf8_lossy(&chunk)
                )
                .into());
            }
            Some(ShellV2Event::Exit(code)) => {
                return Err(format!("idle command exited early with code {code}").into());
            }
            None => return Err("unexpected EOF before IDLE_BEFORE".into()),
        }
    }

    let idle_wait_start = Instant::now();
    let mut after_buf = Vec::new();
    let mut idle_exit = None;
    while let Some(event) = idle_session.next_event()? {
        match event {
            ShellV2Event::Stdout(chunk) => after_buf.extend_from_slice(&chunk),
            ShellV2Event::Stderr(chunk) => {
                return Err(format!(
                    "unexpected stderr after idle wait: {}",
                    String::from_utf8_lossy(&chunk)
                )
                .into());
            }
            ShellV2Event::Exit(code) => idle_exit = Some(code),
        }
    }
    let idle_elapsed = idle_wait_start.elapsed();
    assert!(
        idle_elapsed >= Duration::from_secs(6),
        "expected >6s silent idle wait, elapsed was {:?}",
        idle_elapsed
    );
    assert_eq!(String::from_utf8_lossy(&after_buf).trim(), "IDLE_AFTER");
    assert_eq!(idle_exit, Some(0));

    // 4. Streaming `logcat -t 10` read + clean close.
    let t_logcat = Instant::now();
    let mut log_session = device.shell_v2_session(["logcat", "-t", "10"])?;
    let mut log_stdout = Vec::new();
    let mut log_chunks = 0_usize;
    let mut log_exit = None;
    while let Some(event) = log_session.next_event()? {
        match event {
            ShellV2Event::Stdout(chunk) => {
                log_chunks += 1;
                log_stdout.extend_from_slice(&chunk);
            }
            ShellV2Event::Stderr(_) => {}
            ShellV2Event::Exit(code) => log_exit = Some(code),
        }
    }
    let logcat_elapsed = t_logcat.elapsed();
    let log_text = String::from_utf8_lossy(&log_stdout);
    let log_lines = log_text.lines().count();
    assert_eq!(log_exit, Some(0));
    assert!(log_lines >= 1, "expected at least one logcat line");

    println!(
        "[blocking] shell_v2: oneshot={} ms, interactive cat={} ms, silent_idle={} ms, logcat -t 10 ({} lines / {} chunks / {} bytes)={} ms",
        oneshot_elapsed.as_millis(),
        cat_elapsed.as_millis(),
        idle_elapsed.as_millis(),
        log_lines,
        log_chunks,
        log_stdout.len(),
        logcat_elapsed.as_millis()
    );
    Ok(())
}

#[test]
fn blocking_forward_and_reverse_full_lifecycle() -> Result<(), Box<dyn std::error::Error>> {
    let Some((client, serial)) = configured_client()? else {
        return Ok(());
    };
    let _net_guard = NET_RULE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let device = client.device(&serial);

    // --- Forward lifecycle ---
    let t_fwd = Instant::now();
    let mut fwd_guard = ForwardRuleGuard::new(device.clone());

    let p1 = radb::utils::get_free_port()?;
    let p2 = radb::utils::get_free_port()?;
    let p3 = radb::utils::get_free_port()?;
    let local1 = format!("tcp:{p1}");
    let local2 = format!("tcp:{p2}");
    let local3 = format!("tcp:{p3}");
    let fwd_remote1 = format!("tcp:{}", unique_device_tcp_port(1));
    let fwd_remote2 = format!("tcp:{}", unique_device_tcp_port(2));
    let fwd_remote_norebind = format!("tcp:{}", unique_device_tcp_port(3));
    let remote_abs = format!("localabstract:{}", unique_tag("fwd_abs"));

    device.forward(&local1, &fwd_remote1, false)?;
    fwd_guard.track(local1.clone());

    let list_after_add = device.forward_list()?;
    assert!(
        list_after_add
            .iter()
            .any(|f| f.serial == serial && f.local == local1 && f.remote == fwd_remote1),
        "forward_list() missing newly added rule {local1}: {:?}",
        list_after_add
    );
    let client_list = client.forward_list()?;
    assert!(client_list
        .iter()
        .any(|f| f.serial == serial && f.local == local1 && f.remote == fwd_remote1));

    // norebind=true on an already-bound local port must fail cleanly.
    let norebind_err = device
        .forward(&local1, &fwd_remote_norebind, true)
        .expect_err("forward with norebind=true on existing local port must fail");
    assert!(matches!(norebind_err, AdbError::CommandFailed { .. }));

    device.forward_remove(&local1)?;
    fwd_guard.disarm(&local1);
    let list_after_remove = device.forward_list()?;
    assert!(
        !list_after_remove
            .iter()
            .any(|f| f.serial == serial && f.local == local1),
        "forward_remove did not remove {local1}"
    );

    // Removing a non-existent forward rule returns CommandFailed.
    let missing_fwd_err = device
        .forward_remove(&local1)
        .expect_err("removing non-existent forward must fail");
    assert!(matches!(missing_fwd_err, AdbError::CommandFailed { .. }));

    // Multiple forward rules + forward_remove_all.
    device.forward(&local2, &fwd_remote2, false)?;
    fwd_guard.track(local2.clone());
    device.forward(&local3, &remote_abs, false)?;
    fwd_guard.track(local3.clone());

    let list_multi = device.forward_list()?;
    assert!(list_multi
        .iter()
        .any(|f| f.serial == serial && f.local == local2 && f.remote == fwd_remote2));
    assert!(list_multi
        .iter()
        .any(|f| f.serial == serial && f.local == local3 && f.remote == remote_abs));

    device.forward_remove_all()?;
    fwd_guard.disarm_all();
    let list_after_clear = device.forward_list()?;
    assert!(
        !list_after_clear.iter().any(|f| f.serial == serial),
        "forward_remove_all left rules behind: {:?}",
        list_after_clear
    );
    let fwd_elapsed = t_fwd.elapsed();

    // --- Reverse lifecycle ---
    let t_rev = Instant::now();
    let mut rev_guard = ReverseRuleGuard::new(device.clone());

    let hp1 = radb::utils::get_free_port()?;
    let hp2 = radb::utils::get_free_port()?;
    let hp3 = radb::utils::get_free_port()?;
    let host1 = format!("tcp:{hp1}");
    let host2 = format!("tcp:{hp2}");
    let host3 = format!("tcp:{hp3}");
    let rev_remote1 = format!("tcp:{}", unique_device_tcp_port(11));
    let rev_remote2 = format!("tcp:{}", unique_device_tcp_port(12));
    let rev_remote3 = format!("localabstract:{}", unique_tag("rev_abs"));

    device.reverse(&rev_remote1, &host1, false)?;
    rev_guard.track(rev_remote1.clone());

    let rev_list_after_add = device.reverse_list()?;
    assert!(
        rev_list_after_add
            .iter()
            .any(|r| r.remote == rev_remote1 && r.local == host1),
        "reverse_list() missing newly added rule {rev_remote1}: {:?}",
        rev_list_after_add
    );

    let rev_norebind_err = device
        .reverse(&rev_remote1, &host2, true)
        .expect_err("reverse with norebind=true on existing remote port must fail");
    assert!(matches!(rev_norebind_err, AdbError::CommandFailed { .. }));

    device.reverse_remove(&rev_remote1)?;
    rev_guard.disarm(&rev_remote1);
    let rev_list_after_remove = device.reverse_list()?;
    assert!(
        !rev_list_after_remove
            .iter()
            .any(|r| r.remote == rev_remote1),
        "reverse_remove did not remove {rev_remote1}"
    );

    let missing_rev_err = device
        .reverse_remove(&rev_remote1)
        .expect_err("removing non-existent reverse must fail");
    assert!(matches!(missing_rev_err, AdbError::CommandFailed { .. }));

    // Multiple reverse rules + reverse_remove_all.
    device.reverse(&rev_remote2, &host2, false)?;
    rev_guard.track(rev_remote2.clone());
    device.reverse(&rev_remote3, &host3, false)?;
    rev_guard.track(rev_remote3.clone());

    let rev_multi = device.reverse_list()?;
    assert!(rev_multi
        .iter()
        .any(|r| r.remote == rev_remote2 && r.local == host2));
    assert!(rev_multi
        .iter()
        .any(|r| r.remote == rev_remote3 && r.local == host3));

    device.reverse_remove_all()?;
    rev_guard.disarm_all();
    let rev_after_clear = device.reverse_list()?;
    assert!(
        rev_after_clear.is_empty(),
        "reverse_remove_all left rules behind: {:?}",
        rev_after_clear
    );
    let rev_elapsed = t_rev.elapsed();

    println!(
        "[blocking] forward lifecycle={} ms, reverse lifecycle={} ms",
        fwd_elapsed.as_millis(),
        rev_elapsed.as_millis()
    );
    Ok(())
}

#[test]
fn blocking_create_connection_errors_and_roundtrips() -> Result<(), Box<dyn std::error::Error>> {
    let Some(device) = configured_device()? else {
        return Ok(());
    };
    let _net_guard = NET_RULE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut rev_guard = ReverseRuleGuard::new(device.clone());

    let t0 = Instant::now();

    // 1. Unlistening endpoints must immediately return structured AdbError (no hang/EOF-panic).
    let unlistening_port = unique_device_tcp_port(40);
    let tcp_err = device
        .create_connection(NetworkEndpoint::Tcp(unlistening_port))
        .expect_err("unlistening tcp endpoint must fail");
    assert!(
        matches!(tcp_err, AdbError::CommandFailed { .. }),
        "expected CommandFailed for unlistening Tcp, got: {:?}",
        tcp_err
    );

    let abs_err = device
        .create_connection(NetworkEndpoint::LocalAbstract(unique_tag("unlist_abs")))
        .expect_err("unlistening localabstract endpoint must fail");
    assert!(
        matches!(abs_err, AdbError::CommandFailed { .. }),
        "expected CommandFailed for unlistening LocalAbstract, got: {:?}",
        abs_err
    );

    let fs_err = device
        .create_connection(NetworkEndpoint::LocalFilesystem(remote_tmp_path(
            "unlist_fs",
            "sock",
        )))
        .expect_err("unlistening localfilesystem endpoint must fail");
    assert!(
        matches!(fs_err, AdbError::CommandFailed { .. }),
        "expected CommandFailed for unlistening LocalFilesystem, got: {:?}",
        fs_err
    );
    let err_elapsed = t0.elapsed();

    // 2. Connected Tcp roundtrip: host TcpListener exposed on device via reverse tcp:<port>.
    let t_tcp = Instant::now();
    let tcp_req = b"RADB_BLK_PING_TCP";
    let tcp_reply = b"RADB_BLK_PONG_TCP";
    let tcp_server = HostEchoServer::start(tcp_req, tcp_reply)?;
    let dev_tcp_port = unique_device_tcp_port(50);
    let rev_tcp_spec = format!("tcp:{dev_tcp_port}");
    device.reverse(&rev_tcp_spec, &format!("tcp:{}", tcp_server.port()), false)?;
    rev_guard.track(rev_tcp_spec.clone());

    let mut tcp_conn = device.create_connection(NetworkEndpoint::Tcp(dev_tcp_port))?;
    tcp_conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    tcp_conn.set_write_timeout(Some(Duration::from_secs(5)))?;
    tcp_conn.write_all(tcp_req)?;
    tcp_conn.flush()?;
    let mut tcp_got = vec![0_u8; tcp_reply.len()];
    tcp_conn.read_exact(&mut tcp_got)?;
    drop(tcp_conn);
    tcp_server.finish()?;
    device.reverse_remove(&rev_tcp_spec)?;
    rev_guard.disarm(&rev_tcp_spec);
    assert_eq!(tcp_got.as_slice(), tcp_reply);
    let tcp_elapsed = t_tcp.elapsed();

    // 3. Connected LocalAbstract roundtrip (also exercising create_connection_with_type).
    let t_abs = Instant::now();
    let abs_req = b"RADB_BLK_PING_ABS";
    let abs_reply = b"RADB_BLK_PONG_ABS";
    let abs_server = HostEchoServer::start(abs_req, abs_reply)?;
    let abs_name = unique_tag("conn_abs");
    let rev_abs_spec = format!("localabstract:{abs_name}");
    device.reverse(&rev_abs_spec, &format!("tcp:{}", abs_server.port()), false)?;
    rev_guard.track(rev_abs_spec.clone());

    let mut abs_conn =
        device.create_connection(NetworkEndpoint::LocalAbstract(abs_name.clone()))?;
    abs_conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    abs_conn.set_write_timeout(Some(Duration::from_secs(5)))?;
    abs_conn.write_all(abs_req)?;
    abs_conn.flush()?;
    let mut abs_got = vec![0_u8; abs_reply.len()];
    abs_conn.read_exact(&mut abs_got)?;
    drop(abs_conn);
    abs_server.finish()?;
    assert_eq!(abs_got.as_slice(), abs_reply);

    // Verify legacy create_connection_with_type(NetworkType::LocalAbstract, ...) parity.
    let legacy_req = b"RADB_BLK_LEGACY_1";
    let legacy_reply = b"RADB_BLK_LEGACY_2";
    let legacy_server = HostEchoServer::start(legacy_req, legacy_reply)?;
    let rev_legacy_spec = format!("localabstract:{}", unique_tag("conn_abs_legacy"));
    let legacy_name = rev_legacy_spec
        .strip_prefix("localabstract:")
        .unwrap()
        .to_string();
    device.reverse(
        &rev_legacy_spec,
        &format!("tcp:{}", legacy_server.port()),
        false,
    )?;
    rev_guard.track(rev_legacy_spec.clone());

    let mut legacy_conn =
        device.create_connection_with_type(NetworkType::LocalAbstract, &legacy_name)?;
    legacy_conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    legacy_conn.set_write_timeout(Some(Duration::from_secs(5)))?;
    legacy_conn.write_all(legacy_req)?;
    legacy_conn.flush()?;
    let mut legacy_got = vec![0_u8; legacy_reply.len()];
    legacy_conn.read_exact(&mut legacy_got)?;
    drop(legacy_conn);
    legacy_server.finish()?;
    device.reverse_remove(&rev_legacy_spec)?;
    rev_guard.disarm(&rev_legacy_spec);
    device.reverse_remove(&rev_abs_spec)?;
    rev_guard.disarm(&rev_abs_spec);
    assert_eq!(legacy_got.as_slice(), legacy_reply);
    let abs_elapsed = t_abs.elapsed();

    // 4. Connected LocalFilesystem check via strictly read-only stock AOSP `/dev/socket/prng_seeder`
    //    (streams entropy bytes and closes with clean EOF).
    let t_fs = Instant::now();
    let mut fs_conn = device.create_connection(NetworkEndpoint::LocalFilesystem(
        "/dev/socket/prng_seeder".into(),
    ))?;
    fs_conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut entropy = Vec::new();
    fs_conn.read_to_end(&mut entropy)?;
    let fs_elapsed = t_fs.elapsed();
    assert!(
        entropy.len() >= 32,
        "expected entropy bytes from /dev/socket/prng_seeder, got {} bytes",
        entropy.len()
    );
    assert!(
        entropy.iter().any(|&b| b != 0),
        "entropy payload from /dev/socket/prng_seeder must not be all zeros"
    );

    println!(
        "[blocking] create_connection: unlistening_errors={} ms, tcp_roundtrip={} ms, localabstract_roundtrip={} ms, localfilesystem(/dev/socket/prng_seeder {} bytes)={} ms",
        err_elapsed.as_millis(),
        tcp_elapsed.as_millis(),
        abs_elapsed.as_millis(),
        entropy.len(),
        fs_elapsed.as_millis()
    );
    Ok(())
}
