use futures_util::StreamExt;
use radb::beans::{
    DeviceShort, DeviceState, ForwardItem, NetworkEndpoint, NetworkType, ReverseItem,
};
use radb::protocols::shell_v2::{
    encode_shell_v2_packet, SHELL_V2_ID_CLOSE_STDIN, SHELL_V2_ID_EXIT, SHELL_V2_ID_STDERR,
    SHELL_V2_ID_STDIN, SHELL_V2_ID_STDOUT, SHELL_V2_ID_WINDOW_SIZE,
};
use radb::sync_protocol::SYNC_DATA_MAX;
use radb::{AdbClient, AdbDevice, AdbError, ShellV2Event};
use std::collections::HashMap;
use std::io::Cursor;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

#[derive(Debug, Clone)]
struct RecordedPush {
    remote_spec: String,
    chunk_lengths: Vec<usize>,
    payload: Vec<u8>,
    mtime: u32,
}

#[derive(Debug, Default)]
struct MockState {
    commands_seen: Vec<String>,
    connection_count: usize,
    forwards: Vec<ForwardItem>,
    reverses: Vec<ReverseItem>,
    pushes: Vec<RecordedPush>,
    fail_push_for: HashMap<String, String>,
    fail_push_early_for: HashMap<String, String>,
    sync_stat_entries: HashMap<String, (u32, u32, u32)>,
    sync_recv_payload: Option<Vec<u8>>,
    forward_double_okay_port: bool,
    reverse_double_okay: bool,
    reverse_single_okay_list: bool,
    fail_reverse_remove: Option<String>,
    fail_connect_for: HashMap<String, String>,
    shell_v2_received_stdin: Vec<u8>,
    shell_v2_closed_stdin: bool,
    shell_v2_window_sizes: Vec<String>,
    exec_payloads: HashMap<String, Vec<u8>>,
    devices_short_resp: String,
    devices_long_resp: String,
    track_updates: Vec<String>,
    track_long_updates: Vec<String>,
    track_step_notify: Option<Arc<Notify>>,
}

struct MockAdbServer {
    addr: SocketAddr,
    state: Arc<Mutex<MockState>>,
    _task: tokio::task::JoinHandle<()>,
}

impl MockAdbServer {
    async fn start(initial_state: MockState) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(initial_state));
        let state_clone = Arc::clone(&state);

        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let state = Arc::clone(&state_clone);
                tokio::spawn(async move {
                    let _ = handle_connection(stream, state).await;
                });
            }
        });

        Self {
            addr,
            state,
            _task: task,
        }
    }
}

impl Drop for MockAdbServer {
    fn drop(&mut self) {
        self._task.abort();
    }
}

async fn read_adb_command(stream: &mut TcpStream) -> std::io::Result<Option<String>> {
    let mut len_buf = [0_u8; 4];
    let mut read_total = 0;
    while read_total < 4 {
        let n = stream.read(&mut len_buf[read_total..]).await?;
        if n == 0 {
            if read_total == 0 {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated command length",
            ));
        }
        read_total += n;
    }
    let len_str = std::str::from_utf8(&len_buf).unwrap();
    let len = usize::from_str_radix(len_str, 16).unwrap();
    let mut cmd_buf = vec![0_u8; len];
    stream.read_exact(&mut cmd_buf).await?;
    Ok(Some(String::from_utf8_lossy(&cmd_buf).into_owned()))
}

async fn write_protocol_string(stream: &mut TcpStream, s: &str) -> std::io::Result<()> {
    let bytes = s.as_bytes();
    let header = format!("{:04x}", bytes.len());
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(bytes).await?;
    stream.flush().await
}

async fn write_fail(stream: &mut TcpStream, msg: &str) -> std::io::Result<()> {
    stream.write_all(b"FAIL").await?;
    write_protocol_string(stream, msg).await
}

async fn handle_connection(
    mut stream: TcpStream,
    state: Arc<Mutex<MockState>>,
) -> std::io::Result<()> {
    {
        let mut guard = state.lock().unwrap();
        guard.connection_count += 1;
    }

    let Some(cmd) = read_adb_command(&mut stream).await? else {
        // Probe connect (e.g. AdbClient::connect) closes immediately without command.
        return Ok(());
    };

    {
        let mut guard = state.lock().unwrap();
        guard.commands_seen.push(cmd.clone());
    }

    // Host commands close the TCP connection right after sending the response,
    // matching real ADB server behavior.
    if cmd == "host:version" {
        stream.write_all(b"OKAY").await?;
        write_protocol_string(&mut stream, "0029").await?; // 41
        return Ok(());
    }

    if cmd == "host:devices" {
        let resp = state.lock().unwrap().devices_short_resp.clone();
        stream.write_all(b"OKAY").await?;
        write_protocol_string(&mut stream, &resp).await?;
        return Ok(());
    }

    if cmd == "host:devices-l" {
        let resp = state.lock().unwrap().devices_long_resp.clone();
        stream.write_all(b"OKAY").await?;
        write_protocol_string(&mut stream, &resp).await?;
        return Ok(());
    }

    if cmd == "host:track-devices" || cmd == "host:track-devices-l" {
        stream.write_all(b"OKAY").await?;
        let (updates, notify) = {
            let guard = state.lock().unwrap();
            let updates = if cmd == "host:track-devices" {
                guard.track_updates.clone()
            } else {
                guard.track_long_updates.clone()
            };
            (updates, guard.track_step_notify.clone())
        };
        for (idx, snapshot) in updates.iter().enumerate() {
            if idx > 0 {
                if let Some(ref gate) = notify {
                    gate.notified().await;
                }
            }
            write_protocol_string(&mut stream, snapshot).await?;
        }
        return Ok(());
    }

    if cmd == "host:list-forward" {
        let resp = format_forwards(&state.lock().unwrap().forwards);
        stream.write_all(b"OKAY").await?;
        write_protocol_string(&mut stream, &resp).await?;
        return Ok(());
    }

    // host-serial:<sn>:<subcmd> or host-transport-id:<id>:<subcmd>
    if let Some(rest) = cmd
        .strip_prefix("host-serial:")
        .or_else(|| cmd.strip_prefix("host-transport-id:"))
    {
        let (target, subcmd) = rest.split_once(':').unwrap_or((rest, ""));
        if subcmd == "list-forward" {
            let resp = format_forwards(&state.lock().unwrap().forwards);
            stream.write_all(b"OKAY").await?;
            write_protocol_string(&mut stream, &resp).await?;
            return Ok(());
        }
        if let Some(spec) = subcmd.strip_prefix("forward:") {
            let spec = spec.strip_prefix("norebind:").unwrap_or(spec);
            if let Some((local, remote)) = spec.split_once(';') {
                let double_okay_port = {
                    let mut guard = state.lock().unwrap();
                    guard.forwards.push(ForwardItem::new(target, local, remote));
                    guard.forward_double_okay_port
                };
                stream.write_all(b"OKAY").await?;
                if double_okay_port {
                    stream.write_all(b"OKAY").await?;
                    if let Some(port) = local.strip_prefix("tcp:") {
                        write_protocol_string(&mut stream, port).await?;
                    }
                }
                return Ok(());
            }
        }
        if let Some(local) = subcmd.strip_prefix("killforward:") {
            let (removed, double_okay_port) = {
                let mut guard = state.lock().unwrap();
                let before = guard.forwards.len();
                guard.forwards.retain(|f| f.local != local);
                (
                    guard.forwards.len() < before,
                    guard.forward_double_okay_port,
                )
            };
            if removed {
                stream.write_all(b"OKAY").await?;
                if double_okay_port {
                    stream.write_all(b"OKAY").await?;
                }
            } else {
                write_fail(&mut stream, &format!("listener '{}' not found", local)).await?;
            }
            return Ok(());
        }
        if subcmd == "killforward-all" {
            let double_okay_port = {
                let mut guard = state.lock().unwrap();
                guard.forwards.clear();
                guard.forward_double_okay_port
            };
            stream.write_all(b"OKAY").await?;
            if double_okay_port {
                stream.write_all(b"OKAY").await?;
            }
            return Ok(());
        }
        if subcmd == "get-state" {
            stream.write_all(b"OKAY").await?;
            write_protocol_string(&mut stream, "device").await?;
            return Ok(());
        }
        if subcmd == "features" {
            stream.write_all(b"OKAY").await?;
            write_protocol_string(&mut stream, "shell_v2,cmd,stat_v2,ls_v2").await?;
            return Ok(());
        }
        write_fail(&mut stream, &format!("unknown host service '{}'", subcmd)).await?;
        return Ok(());
    }

    // Device transport switch: host:transport:<sn> or host:transport-id:<id>
    if cmd.starts_with("host:transport:") || cmd.starts_with("host:transport-id:") {
        stream.write_all(b"OKAY").await?;
        let Some(service) = read_adb_command(&mut stream).await? else {
            return Ok(());
        };
        {
            let mut guard = state.lock().unwrap();
            guard.commands_seen.push(service.clone());
        }
        return handle_device_service(stream, service, state).await;
    }

    write_fail(&mut stream, &format!("unknown command: {}", cmd)).await?;
    Ok(())
}

fn format_forwards(items: &[ForwardItem]) -> String {
    items
        .iter()
        .map(|f| format!("{} {} {}", f.serial, f.local, f.remote))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_reverses(items: &[ReverseItem]) -> String {
    items
        .iter()
        .map(|r| format!("{} {} {}", r.serial, r.remote, r.local))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn handle_device_service(
    mut stream: TcpStream,
    service: String,
    state: Arc<Mutex<MockState>>,
) -> std::io::Result<()> {
    if service == "sync:" {
        stream.write_all(b"OKAY").await?;
        return handle_sync_service(stream, state).await;
    }

    if let Some(exec_cmd) = service.strip_prefix("exec:") {
        let payload = state
            .lock()
            .unwrap()
            .exec_payloads
            .get(exec_cmd)
            .cloned()
            .unwrap_or_else(|| b"default\nraw\nbytes\x00\xff".to_vec());
        stream.write_all(b"OKAY").await?;
        stream.write_all(&payload).await?;
        stream.flush().await?;
        return Ok(());
    }

    if let Some(v2_cmd) = service.strip_prefix("shell,v2,raw:") {
        stream.write_all(b"OKAY").await?;
        return handle_shell_v2_service(stream, v2_cmd.to_string(), state).await;
    }

    if let Some(shell_cmd) = service.strip_prefix("shell:") {
        stream.write_all(b"OKAY").await?;
        stream
            .write_all(format!("shell-out:{}\n", shell_cmd).as_bytes())
            .await?;
        stream.flush().await?;
        return Ok(());
    }

    if let Some(rev_cmd) = service.strip_prefix("reverse:") {
        let (double_okay, single_okay_list) = {
            let guard = state.lock().unwrap();
            (guard.reverse_double_okay, guard.reverse_single_okay_list)
        };
        // First OKAY: adbd accepted the reverse: service channel.
        stream.write_all(b"OKAY").await?;
        if let Some(spec) = rev_cmd.strip_prefix("forward:") {
            let spec = spec.strip_prefix("norebind:").unwrap_or(spec);
            if let Some((remote, local)) = spec.split_once(';') {
                state
                    .lock()
                    .unwrap()
                    .reverses
                    .push(ReverseItem::new("UsbFfs", remote, local));
                if double_okay {
                    stream.write_all(b"OKAY").await?;
                    if single_okay_list {
                        if let Some(port) = remote.strip_prefix("tcp:") {
                            write_protocol_string(&mut stream, port).await?;
                        }
                    }
                }
                return Ok(());
            }
        }
        if rev_cmd == "list-forward" {
            let resp = format_reverses(&state.lock().unwrap().reverses);
            if double_okay && !single_okay_list {
                stream.write_all(b"OKAY").await?;
            }
            write_protocol_string(&mut stream, &resp).await?;
            return Ok(());
        }
        if let Some(remote) = rev_cmd.strip_prefix("killforward:") {
            let fail_msg = state.lock().unwrap().fail_reverse_remove.clone();
            if let Some(msg) = fail_msg {
                write_fail(&mut stream, &msg).await?;
                return Ok(());
            }
            let removed = {
                let mut guard = state.lock().unwrap();
                let before = guard.reverses.len();
                guard.reverses.retain(|r| r.remote != remote);
                guard.reverses.len() < before
            };
            if removed {
                if double_okay {
                    stream.write_all(b"OKAY").await?;
                }
            } else {
                write_fail(
                    &mut stream,
                    &format!("reverse listener '{}' not found", remote),
                )
                .await?;
            }
            return Ok(());
        }
        if rev_cmd == "killforward-all" {
            state.lock().unwrap().reverses.clear();
            if double_okay {
                stream.write_all(b"OKAY").await?;
            }
            return Ok(());
        }
        write_fail(&mut stream, &format!("unsupported reverse: {}", rev_cmd)).await?;
        return Ok(());
    }

    if service.starts_with("tcp:")
        || service.starts_with("localabstract:")
        || service.starts_with("localfilesystem:")
    {
        let fail_reason = state
            .lock()
            .unwrap()
            .fail_connect_for
            .get(&service)
            .cloned();
        if let Some(reason) = fail_reason {
            write_fail(&mut stream, &reason).await?;
            return Ok(());
        }
        stream.write_all(b"OKAY").await?;
        let mut buf = [0_u8; 1024];
        let n = stream.read(&mut buf).await?;
        let reply = format!(
            "connected:{}:{}",
            service,
            String::from_utf8_lossy(&buf[..n])
        );
        stream.write_all(reply.as_bytes()).await?;
        stream.flush().await?;
        return Ok(());
    }

    write_fail(&mut stream, &format!("unknown device service: {}", service)).await?;
    Ok(())
}

async fn handle_sync_service(
    mut stream: TcpStream,
    state: Arc<Mutex<MockState>>,
) -> std::io::Result<()> {
    let mut cmd_id = [0_u8; 4];
    stream.read_exact(&mut cmd_id).await?;
    let mut len_bytes = [0_u8; 4];
    stream.read_exact(&mut len_bytes).await?;
    let path_len = u32::from_le_bytes(len_bytes) as usize;
    let mut path_buf = vec![0_u8; path_len];
    stream.read_exact(&mut path_buf).await?;
    let path_spec = String::from_utf8_lossy(&path_buf).into_owned();

    if &cmd_id == b"SEND" {
        let remote_path = path_spec.split(',').next().unwrap_or(&path_spec);
        let early_fail_reason = state
            .lock()
            .unwrap()
            .fail_push_early_for
            .get(remote_path)
            .cloned();

        if let Some(reason) = early_fail_reason {
            // Simulate real adbd immediately sending FAIL on open() failure
            // and closing its write half cleanly (without sending a TCP RST
            // before the client has read the FAIL frame).
            stream.write_all(b"FAIL").await?;
            stream
                .write_all(&(reason.len() as u32).to_le_bytes())
                .await?;
            stream.write_all(reason.as_bytes()).await?;
            stream.flush().await?;
            stream.shutdown().await?;
            let mut drain = [0_u8; 8192];
            while stream.read(&mut drain).await.unwrap_or(0) > 0 {}
            return Ok(());
        }

        let mut chunk_lengths = Vec::new();
        let mut payload = Vec::new();
        let mtime;

        loop {
            let mut frame_id = [0_u8; 4];
            stream.read_exact(&mut frame_id).await?;
            let mut frame_arg = [0_u8; 4];
            stream.read_exact(&mut frame_arg).await?;
            let arg_val = u32::from_le_bytes(frame_arg);

            if &frame_id == b"DATA" {
                let chunk_len = arg_val as usize;
                assert!(
                    chunk_len <= SYNC_DATA_MAX,
                    "sync DATA chunk exceeded 64KB limit: {}",
                    chunk_len
                );
                let mut chunk = vec![0_u8; chunk_len];
                stream.read_exact(&mut chunk).await?;
                chunk_lengths.push(chunk_len);
                payload.extend_from_slice(&chunk);
            } else if &frame_id == b"DONE" {
                mtime = arg_val;
                break;
            } else {
                panic!(
                    "Unexpected sync SEND frame: {}",
                    String::from_utf8_lossy(&frame_id)
                );
            }
        }

        let fail_reason = state
            .lock()
            .unwrap()
            .fail_push_for
            .get(remote_path)
            .cloned();

        state.lock().unwrap().pushes.push(RecordedPush {
            remote_spec: path_spec,
            chunk_lengths,
            payload,
            mtime,
        });

        if let Some(reason) = fail_reason {
            stream.write_all(b"FAIL").await?;
            stream
                .write_all(&(reason.len() as u32).to_le_bytes())
                .await?;
            stream.write_all(reason.as_bytes()).await?;
        } else {
            stream.write_all(b"OKAY").await?;
            stream.write_all(&0_u32.to_le_bytes()).await?;
        }
        stream.flush().await?;
        return Ok(());
    }

    if &cmd_id == b"STAT" {
        let (mode, size, mtime) = state
            .lock()
            .unwrap()
            .sync_stat_entries
            .get(&path_spec)
            .copied()
            .unwrap_or((0, 0, 0));
        stream.write_all(b"STAT").await?;
        stream.write_all(&mode.to_le_bytes()).await?;
        stream.write_all(&size.to_le_bytes()).await?;
        stream.write_all(&mtime.to_le_bytes()).await?;
        stream.flush().await?;
        return Ok(());
    }

    if &cmd_id == b"RECV" {
        let data = state
            .lock()
            .unwrap()
            .sync_recv_payload
            .clone()
            .unwrap_or_else(|| b"pulled-binary\x00\n\xffpayload".to_vec());
        for chunk in data.chunks(SYNC_DATA_MAX) {
            stream.write_all(b"DATA").await?;
            stream
                .write_all(&(chunk.len() as u32).to_le_bytes())
                .await?;
            stream.write_all(chunk).await?;
        }
        stream.write_all(b"DONE").await?;
        stream.write_all(&0_u32.to_le_bytes()).await?;
        stream.flush().await?;
        return Ok(());
    }

    Ok(())
}

async fn handle_shell_v2_service(
    mut stream: TcpStream,
    cmd: String,
    state: Arc<Mutex<MockState>>,
) -> std::io::Result<()> {
    if cmd == "oneshot_mixed" {
        let p1 = encode_shell_v2_packet(SHELL_V2_ID_STDOUT, b"line1\nline2\n").unwrap();
        let p2 = encode_shell_v2_packet(SHELL_V2_ID_STDERR, b"warn: something\n").unwrap();
        let p3 = encode_shell_v2_packet(SHELL_V2_ID_STDOUT, b"tail\x00bin\n").unwrap();
        let p4 = encode_shell_v2_packet(SHELL_V2_ID_EXIT, &[42]).unwrap();
        stream.write_all(&p1).await?;
        stream.write_all(&p2).await?;
        stream.write_all(&p3).await?;
        stream.write_all(&p4).await?;
        stream.flush().await?;
        return Ok(());
    }

    if cmd == "interactive_daemon" {
        // Send an initial greeting before reading client stdin (like app_process startup).
        let ready = encode_shell_v2_packet(SHELL_V2_ID_STDOUT, b"daemon ready\n").unwrap();
        stream.write_all(&ready).await?;
        stream.flush().await?;

        loop {
            let mut hdr = [0_u8; 5];
            if stream.read_exact(&mut hdr).await.is_err() {
                break;
            }
            let id = hdr[0];
            let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
            let mut payload = vec![0_u8; len];
            if len > 0 {
                stream.read_exact(&mut payload).await?;
            }
            match id {
                SHELL_V2_ID_STDIN => {
                    state
                        .lock()
                        .unwrap()
                        .shell_v2_received_stdin
                        .extend_from_slice(&payload);
                    let echo = encode_shell_v2_packet(
                        SHELL_V2_ID_STDOUT,
                        format!("echo:{}", String::from_utf8_lossy(&payload)).as_bytes(),
                    )
                    .unwrap();
                    stream.write_all(&echo).await?;
                    stream.flush().await?;
                }
                SHELL_V2_ID_WINDOW_SIZE => {
                    state
                        .lock()
                        .unwrap()
                        .shell_v2_window_sizes
                        .push(String::from_utf8_lossy(&payload).into_owned());
                    let err_notice =
                        encode_shell_v2_packet(SHELL_V2_ID_STDERR, b"resized\n").unwrap();
                    stream.write_all(&err_notice).await?;
                    stream.flush().await?;
                }
                SHELL_V2_ID_CLOSE_STDIN => {
                    state.lock().unwrap().shell_v2_closed_stdin = true;
                    let exit = encode_shell_v2_packet(SHELL_V2_ID_EXIT, &[0]).unwrap();
                    stream.write_all(&exit).await?;
                    stream.flush().await?;
                    break;
                }
                _ => break,
            }
        }
        return Ok(());
    }

    if cmd == "idle_echo" {
        let p1 = encode_shell_v2_packet(SHELL_V2_ID_STDOUT, b"before\n").unwrap();
        stream.write_all(&p1).await?;
        stream.flush().await?;
        tokio::time::sleep(std::time::Duration::from_millis(450)).await;
        let p2 = encode_shell_v2_packet(SHELL_V2_ID_STDOUT, b"after\n").unwrap();
        let p3 = encode_shell_v2_packet(SHELL_V2_ID_EXIT, &[0]).unwrap();
        stream.write_all(&p2).await?;
        stream.write_all(&p3).await?;
        stream.flush().await?;
        return Ok(());
    }

    let ok_out =
        encode_shell_v2_packet(SHELL_V2_ID_STDOUT, format!("ran:{}\n", cmd).as_bytes()).unwrap();
    let ok_exit = encode_shell_v2_packet(SHELL_V2_ID_EXIT, &[0]).unwrap();
    stream.write_all(&ok_out).await?;
    stream.write_all(&ok_exit).await?;
    stream.flush().await?;
    Ok(())
}

/// Custom `AsyncRead` yielding tiny 1000-byte slices to verify coalescing up to 64KB chunks.
struct FragmentedReader {
    data: Vec<u8>,
    pos: usize,
    step: usize,
}

impl AsyncRead for FragmentedReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pos >= self.data.len() {
            return Poll::Ready(Ok(()));
        }
        let remaining = self.data.len() - self.pos;
        let to_copy = remaining.min(self.step).min(buf.remaining());
        buf.put_slice(&self.data[self.pos..self.pos + to_copy]);
        self.pos += to_copy;
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn repeated_client_calls_do_not_hit_eof_and_preserve_states_and_u64_transport_id() {
    let server = MockAdbServer::start(MockState {
        devices_short_resp: "\
emulator-5554\tdevice
192.168.1.9:5555\toffline
UNAUTH01\tunauthorized
BOOT01\tbootloader
REC01\trecovery
SIDE01\tsideload
"
        .to_string(),
        devices_long_resp: "\
emulator-5554          device usb:1-1 product:sdk_gphone model:Pixel_8 device:emu64a transport_id:256
192.168.1.9:5555       offline transport_id:5000000000
UNAUTH01               unauthorized usb:1-2 transport_id:300
BOOT01                 bootloader transport_id:301
REC01                  recovery transport_id:302
SIDE01                 sideload transport_id:303
"
        .to_string(),
        ..Default::default()
    })
    .await;

    let client = AdbClient::connect(server.addr).await.unwrap();

    // Multiple sequential calls on the exact same AdbClient instance must succeed
    // without second-call EOF (each call establishes its own fresh TCP connection).
    assert_eq!(client.server_version().await.unwrap(), "41");
    assert_eq!(client.server_version().await.unwrap(), "41");

    let short = client.devices().await.unwrap();
    assert_eq!(short.len(), 6);
    assert_eq!(
        short[0],
        DeviceShort::new("emulator-5554", DeviceState::Device)
    );
    assert_eq!(
        short[1],
        DeviceShort::new("192.168.1.9:5555", DeviceState::Offline)
    );
    assert_eq!(
        short[2],
        DeviceShort::new("UNAUTH01", DeviceState::Unauthorized)
    );
    assert_eq!(
        short[3],
        DeviceShort::new("BOOT01", DeviceState::Bootloader)
    );
    assert_eq!(short[4], DeviceShort::new("REC01", DeviceState::Recovery));
    assert_eq!(
        short[5],
        DeviceShort::new("SIDE01", DeviceState::Unknown("sideload".into()))
    );

    let long = client.devices_long().await.unwrap();
    assert_eq!(long.len(), 6);
    assert_eq!(long[0].transport_id, Some(256));
    assert_eq!(long[0].model.as_deref(), Some("Pixel_8"));
    assert_eq!(long[0].product.as_deref(), Some("sdk_gphone"));
    assert_eq!(long[0].device.as_deref(), Some("emu64a"));
    assert_eq!(long[0].usb.as_deref(), Some("1-1"));
    assert_eq!(long[1].transport_id, Some(5_000_000_000));
    assert_eq!(long[1].state, DeviceState::Offline);

    let list_short = client.list_devices().await.unwrap();
    assert_eq!(list_short[0].state, Some(DeviceState::Device));
    assert_eq!(list_short[2].state, Some(DeviceState::Unauthorized));

    let list_long = client.list_devices_long().await.unwrap();
    assert_eq!(list_long[0].transport_id, Some(256));
    assert_eq!(
        list_long[0].properties.get("model").map(String::as_str),
        Some("Pixel_8")
    );
    assert_eq!(list_long[1].transport_id, Some(5_000_000_000));

    // Also test device targeted by transport_id > 255 uses `host:transport-id:<id>`
    let dev_tid = client.device_by_transport_id(5_000_000_000);
    assert_eq!(dev_tid.get_state().await.unwrap(), "device");
    assert_eq!(dev_tid.shell("id").await.unwrap(), "shell-out:id\n");

    let commands = server.state.lock().unwrap().commands_seen.clone();
    assert!(commands.contains(&"host-transport-id:5000000000:get-state".to_string()));
    assert!(commands.contains(&"host:transport-id:5000000000".to_string()));
}

#[tokio::test]
async fn track_devices_and_track_devices_long_stream_hotplug_updates() {
    let gate = Arc::new(Notify::new());
    let server = MockAdbServer::start(MockState {
        track_updates: vec![
            "SER1\tdevice\n".to_string(),
            "SER1\tdevice\nSER2\tunauthorized\n".to_string(),
            String::new(), // All devices unplugged (`0000`)
            "SER2\tdevice\n".to_string(),
        ],
        track_long_updates: vec![
            "SER1 device product:p1 model:M1 device:d1 transport_id:400\n".to_string(),
            String::new(),
        ],
        track_step_notify: Some(Arc::clone(&gate)),
        ..Default::default()
    })
    .await;

    let client = AdbClient::new(server.addr);
    let stream = client.track_devices().await.unwrap();
    futures_util::pin_mut!(stream);

    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(first, vec![DeviceShort::new("SER1", DeviceState::Device)]);

    gate.notify_one();
    let second = stream.next().await.unwrap().unwrap();
    assert_eq!(
        second,
        vec![
            DeviceShort::new("SER1", DeviceState::Device),
            DeviceShort::new("SER2", DeviceState::Unauthorized),
        ]
    );

    gate.notify_one();
    let third = stream.next().await.unwrap().unwrap();
    assert!(third.is_empty(), "0000 frame must yield empty Vec");

    gate.notify_one();
    let fourth = stream.next().await.unwrap().unwrap();
    assert_eq!(fourth, vec![DeviceShort::new("SER2", DeviceState::Device)]);

    // Clean EOF closes the stream gracefully without error
    assert!(stream.next().await.is_none());

    // Now test track_devices_long
    let long_stream = client.track_devices_long().await.unwrap();
    futures_util::pin_mut!(long_stream);
    let first_long = long_stream.next().await.unwrap().unwrap();
    assert_eq!(first_long.len(), 1);
    assert_eq!(first_long[0].transport_id, Some(400));
    assert_eq!(first_long[0].model.as_deref(), Some("M1"));

    gate.notify_one();
    let second_long = long_stream.next().await.unwrap().unwrap();
    assert!(second_long.is_empty());
    assert!(long_stream.next().await.is_none());
}

#[tokio::test]
async fn native_sync_send_multichunk_mode_mtime_and_fail_handling() {
    let mut fail_map = HashMap::new();
    fail_map.insert(
        "/system/readonly.bin".to_string(),
        "Read-only file system".to_string(),
    );

    let server = MockAdbServer::start(MockState {
        fail_push_for: fail_map,
        ..Default::default()
    })
    .await;

    let client = AdbClient::new(server.addr);
    let device = client.device("SER-PUSH");

    // 1. Multi-chunk (>64KB = 150_000 bytes) from a fragmented AsyncRead with mode 0o755 & explicit mtime
    let expected_payload: Vec<u8> = (0..150_000_usize).map(|i| (i % 251) as u8).collect();
    let reader = FragmentedReader {
        data: expected_payload.clone(),
        pos: 0,
        step: 1_000,
    };
    let expected_mtime: u32 = 1_710_000_123;
    let pushed = device
        .push_reader_with_mtime(reader, "/data/local/tmp/busybox", 0o755, expected_mtime)
        .await
        .unwrap();
    assert_eq!(pushed, expected_payload.len());

    // 2. Local file push via tokio::fs::File with explicit 0o100755 mode
    let temp = tempfile::NamedTempFile::new().unwrap();
    let local_bytes = b"#!/system/bin/sh\necho ok\n".to_vec();
    tokio::fs::write(temp.path(), &local_bytes).await.unwrap();
    let local_pushed = device
        .push_with_mode(temp.path(), "/data/local/tmp/free_port.sh", 0o100_755)
        .await
        .unwrap();
    assert_eq!(local_pushed, local_bytes.len());

    // 3. Default push (mode 0o100644)
    device
        .push(temp.path(), "/data/local/tmp/default.txt")
        .await
        .unwrap();

    // 4. Server FAIL response decoded cleanly into AdbError
    let err = device
        .push_reader(
            Cursor::new(b"denied".to_vec()),
            "/system/readonly.bin",
            0o644,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, AdbError::ProtocolError { .. }));
    assert!(
        err.to_string().contains("Read-only file system"),
        "unexpected error: {}",
        err
    );

    // 5. Also verify async pull uses tokio::fs::File cleanly
    let pull_dir = tempfile::tempdir().unwrap();
    let pull_dest = pull_dir.path().join("pulled.bin");
    let pull_len = device
        .pull("/data/local/tmp/src.bin", &pull_dest)
        .await
        .unwrap();
    let pulled = tokio::fs::read(&pull_dest).await.unwrap();
    assert_eq!(pull_len, pulled.len());
    assert_eq!(pulled, b"pulled-binary\x00\n\xffpayload");

    let pushes = server.state.lock().unwrap().pushes.clone();
    assert_eq!(pushes.len(), 4);

    // Verify 150KB multi-chunk push framing & mode 0o100755 == 33261 decimal
    assert_eq!(pushes[0].remote_spec, "/data/local/tmp/busybox,33261");
    assert_eq!(pushes[0].chunk_lengths, vec![65_536, 65_536, 18_928]);
    assert_eq!(pushes[0].payload, expected_payload);
    assert_eq!(pushes[0].mtime, expected_mtime);

    // Verify idempotent 0o100755 mode normalization
    assert_eq!(pushes[1].remote_spec, "/data/local/tmp/free_port.sh,33261");
    assert_eq!(pushes[1].payload, local_bytes);

    // Verify default 0o100644 == 33188 decimal
    assert_eq!(pushes[2].remote_spec, "/data/local/tmp/default.txt,33188");
}

#[tokio::test]
async fn exec_stream_preserves_raw_binary_newlines_and_screenshot_uses_exec() {
    // Raw binary payload containing bare '\n' (0x0a), '\r\n', NUL, and high bytes.
    let raw_png_like = vec![
        0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 0x00, 0x0a, 0x0a, 0xff, b'I', b'E',
        b'N', b'D', b'\n',
    ];
    let mut exec_payloads = HashMap::new();
    exec_payloads.insert("screencap -p".to_string(), raw_png_like.clone());
    exec_payloads.insert("perfetto --out -".to_string(), vec![0x0a, 0x00, 0x0a, 0xfe]);

    let server = MockAdbServer::start(MockState {
        exec_payloads,
        ..Default::default()
    })
    .await;

    let device = AdbDevice::new("SER-EXEC", server.addr);

    // exec_stream returns exact bytes with zero \r\n mangling
    let mut stream = device.exec_stream("perfetto --out -").await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    assert_eq!(buf, vec![0x0a, 0x00, 0x0a, 0xfe]);

    // screenshot() uses exec:screencap -p and returns raw PNG bytes verbatim
    let png = device.screenshot().await.unwrap();
    assert_eq!(png, raw_png_like);

    let commands = server.state.lock().unwrap().commands_seen.clone();
    assert!(commands.contains(&"exec:perfetto --out -".to_string()));
    assert!(commands.contains(&"exec:screencap -p".to_string()));
}

#[cfg(feature = "image")]
#[tokio::test]
async fn screenshot_image_decodes_png_when_image_feature_enabled() {
    let img = image::RgbImage::from_pixel(2, 3, image::Rgb([10, 20, 30]));
    let mut png_bytes = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(
            &mut Cursor::new(&mut png_bytes),
            image::ImageOutputFormat::Png,
        )
        .unwrap();

    let mut exec_payloads = HashMap::new();
    exec_payloads.insert("screencap -p".to_string(), png_bytes);

    let server = MockAdbServer::start(MockState {
        exec_payloads,
        ..Default::default()
    })
    .await;

    let device = AdbDevice::new("SER-IMG", server.addr);
    let decoded = device.screenshot_image().await.unwrap();
    assert_eq!(decoded.dimensions(), (2, 3));
    assert_eq!(*decoded.get_pixel(0, 0), image::Rgb([10, 20, 30]));
}

#[tokio::test]
async fn shell_v2_oneshot_and_long_lived_interactive_session() {
    let server = MockAdbServer::start(MockState::default()).await;
    let device = AdbDevice::new("SER-V2", server.addr);

    // 1. One-shot shell_v2 / shell_v2_output separates stdout, stderr, and non-zero exit code
    let output = device.shell_v2("oneshot_mixed").await.unwrap();
    assert_eq!(output.stdout, b"line1\nline2\ntail\x00bin\n");
    assert_eq!(output.stderr, b"warn: something\n");
    assert_eq!(output.exit_code, Some(42));
    assert!(!output.success());

    let output_alias = device.shell_v2_output("echo ok").await.unwrap();
    assert_eq!(output_alias.stdout_string_lossy(), "ran:echo ok\n");
    assert_eq!(output_alias.exit_code, Some(0));
    assert!(output_alias.success());

    // 2. Long-lived split interactive session: stdin + window_size + close_stdin + stdout/stderr/exit
    let session = device.shell_v2_session("interactive_daemon").await.unwrap();
    let (mut reader, mut writer) = session.into_split();

    let ready = reader.next_event().await.unwrap();
    assert_eq!(
        ready,
        Some(ShellV2Event::Stdout(b"daemon ready\n".to_vec()))
    );

    writer.write_stdin(b"hello-daemon\n").await.unwrap();
    let echoed = reader.next_event().await.unwrap();
    assert_eq!(
        echoed,
        Some(ShellV2Event::Stdout(b"echo:hello-daemon\n".to_vec()))
    );

    writer.resize_window(40, 120, 800, 600).await.unwrap();
    let resized = reader.next_event().await.unwrap();
    assert_eq!(resized, Some(ShellV2Event::Stderr(b"resized\n".to_vec())));

    writer.close_stdin().await.unwrap();
    let exit = reader.next_event().await.unwrap();
    assert_eq!(exit, Some(ShellV2Event::Exit(0)));
    assert_eq!(reader.next_event().await.unwrap(), None);

    {
        let guard = server.state.lock().unwrap();
        assert!(guard
            .commands_seen
            .contains(&"shell,v2,raw:oneshot_mixed".to_string()));
        assert!(guard
            .commands_seen
            .contains(&"shell,v2,raw:interactive_daemon".to_string()));
        assert_eq!(guard.shell_v2_received_stdin, b"hello-daemon\n");
        assert!(guard.shell_v2_closed_stdin);
        assert_eq!(guard.shell_v2_window_sizes, vec!["40x120,800x600\0"]);
    }

    // 3. Stream adapter `into_stream()` delivers all demuxed events cleanly
    let stream = device
        .shell_v2_session("oneshot_mixed")
        .await
        .unwrap()
        .into_stream();
    futures_util::pin_mut!(stream);
    let mut events = Vec::new();
    while let Some(evt) = stream.next().await {
        events.push(evt.unwrap());
    }
    assert_eq!(
        events,
        vec![
            ShellV2Event::Stdout(b"line1\nline2\n".to_vec()),
            ShellV2Event::Stderr(b"warn: something\n".to_vec()),
            ShellV2Event::Stdout(b"tail\x00bin\n".to_vec()),
            ShellV2Event::Exit(42),
        ]
    );
}

#[cfg(not(feature = "http"))]
#[tokio::test]
async fn http_install_returns_unsupported_without_http_feature() {
    let server = MockAdbServer::start(MockState::default()).await;
    let device = AdbDevice::new("SER-NOHTTP", server.addr);
    let err = device
        .install("https://example.invalid/app.apk")
        .await
        .unwrap_err();
    assert!(matches!(err, AdbError::Unsupported { .. }));
}

#[tokio::test]
async fn forward_and_reverse_complete_lifecycle_and_create_connection() {
    let server = MockAdbServer::start(MockState {
        reverse_double_okay: true,
        ..Default::default()
    })
    .await;

    let client = AdbClient::new(server.addr);
    let device = client.device("SER-NET");

    // Forward lifecycle
    device
        .forward("tcp:18080", "tcp:8080", false)
        .await
        .unwrap();
    device
        .forward("tcp:18081", "localabstract:radb_test_sock", true)
        .await
        .unwrap();
    let forwards = device.forward_list().await.unwrap();
    assert_eq!(forwards.len(), 2);
    assert_eq!(
        forwards[0],
        ForwardItem::new("SER-NET", "tcp:18080", "tcp:8080")
    );

    device.forward_remove("tcp:18080").await.unwrap();
    assert_eq!(device.forward_list().await.unwrap().len(), 1);

    // Removing non-existent forward returns CommandFailed
    let err = device.forward_remove("tcp:18080").await.unwrap_err();
    assert!(matches!(err, AdbError::CommandFailed { .. }));

    device.forward_remove_all().await.unwrap();
    assert!(device.forward_list().await.unwrap().is_empty());

    // Transport-ID forward_remove uses host-transport-id:<id>:killforward:<local>
    let tid_device = client.device_by_transport_id(512);
    tid_device
        .forward("tcp:19000", "tcp:9000", false)
        .await
        .unwrap();
    tid_device.forward_remove("tcp:19000").await.unwrap();

    // Reverse lifecycle (with real adbd double-OKAY framing)
    device
        .reverse("tcp:9090", "tcp:19090", false)
        .await
        .unwrap();
    device
        .reverse("localabstract:rev_sock", "tcp:19091", true)
        .await
        .unwrap();
    let reverses = device.reverse_list().await.unwrap();
    assert_eq!(reverses.len(), 2);
    assert_eq!(
        reverses[0],
        ReverseItem::new("UsbFfs", "tcp:9090", "tcp:19090")
    );
    assert_eq!(
        reverses[1],
        ReverseItem::new("UsbFfs", "localabstract:rev_sock", "tcp:19091")
    );

    device.reverse_remove("tcp:9090").await.unwrap();
    assert_eq!(device.reverse_list().await.unwrap().len(), 1);

    // Verify adbd second-frame FAIL on reverse_remove propagates as CommandFailed
    server.state.lock().unwrap().fail_reverse_remove =
        Some("listener 'tcp:9999' not found".to_string());
    let rev_err = device.reverse_remove("tcp:9999").await.unwrap_err();
    assert!(matches!(rev_err, AdbError::CommandFailed { .. }));
    assert!(rev_err.to_string().contains("not found"));
    server.state.lock().unwrap().fail_reverse_remove = None;

    device.reverse_remove_all().await.unwrap();
    assert!(device.reverse_list().await.unwrap().is_empty());

    // Also verify single-OKAY reverse_list compatibility
    server.state.lock().unwrap().reverse_double_okay = false;
    device
        .reverse("tcp:7000", "tcp:17000", false)
        .await
        .unwrap();
    assert_eq!(device.reverse_list().await.unwrap().len(), 1);
    device.reverse_remove_all().await.unwrap();

    // create_connection for Tcp, LocalAbstract, LocalFilesystem, and legacy NetworkType
    for (endpoint, expected_service) in [
        (NetworkEndpoint::Tcp(8888), "tcp:8888"),
        (
            NetworkEndpoint::LocalAbstract("Unity-com.example.game".into()),
            "localabstract:Unity-com.example.game",
        ),
        (
            NetworkEndpoint::LocalFilesystem("/data/local/tmp/agent.sock".into()),
            "localfilesystem:/data/local/tmp/agent.sock",
        ),
    ] {
        let mut conn = device.create_connection(endpoint).await.unwrap();
        conn.write_all(b"ping").await.unwrap();
        let mut reply = Vec::new();
        conn.read_to_end(&mut reply).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&reply),
            format!("connected:{}:ping", expected_service)
        );
    }

    let mut legacy_conn = device
        .create_connection_with_type(NetworkType::LocalAbstract, "Unity-legacy")
        .await
        .unwrap();
    legacy_conn.write_all(b"ok").await.unwrap();
    let mut legacy_reply = Vec::new();
    legacy_conn.read_to_end(&mut legacy_reply).await.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&legacy_reply),
        "connected:localabstract:Unity-legacy:ok"
    );

    let cmds = server.state.lock().unwrap().commands_seen.clone();
    assert!(cmds.contains(&"host-serial:SER-NET:killforward:tcp:18080".to_string()));
    assert!(cmds.contains(&"host-serial:SER-NET:killforward-all".to_string()));
    assert!(cmds.contains(&"host-transport-id:512:killforward:tcp:19000".to_string()));
    assert!(cmds.contains(&"reverse:list-forward".to_string()));
    assert!(cmds.contains(&"reverse:killforward:tcp:9090".to_string()));
    assert!(cmds.contains(&"reverse:killforward-all".to_string()));
}

#[cfg(feature = "blocking")]
#[tokio::test]
async fn blocking_client_and_device_work_alongside_async_under_feature_unification() {
    let mut exec_payloads = HashMap::new();
    exec_payloads.insert(
        "screencap -p".to_string(),
        b"\x89PNG\r\n\x1a\nraw\n".to_vec(),
    );

    let server = MockAdbServer::start(MockState {
        devices_short_resp: "BLK01\tdevice\n".to_string(),
        devices_long_resp: "BLK01 device model:Pixel transport_id:600\n".to_string(),
        reverse_double_okay: true,
        exec_payloads,
        ..Default::default()
    })
    .await;

    let addr = server.addr;
    tokio::task::spawn_blocking(move || {
        use std::io::{Read, Write};

        let client = radb::blocking::AdbClient::connect(addr).unwrap();
        // Repeated calls without EOF
        assert_eq!(client.server_version().unwrap(), "41");
        assert_eq!(client.server_version().unwrap(), "41");

        let devices = client.devices_long().unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].transport_id, Some(600));
        assert_eq!(devices[0].state, DeviceState::Device);

        let dev = client.device("BLK01");

        // Native blocking sync:SEND (>64KB)
        let payload: Vec<u8> = (0..100_000_usize).map(|i| (i % 199) as u8).collect();
        let written = dev
            .push_reader_with_mtime(
                Cursor::new(payload),
                "/data/local/tmp/blk.bin",
                0o755,
                1_700_000_000,
            )
            .unwrap();
        assert_eq!(written, 100_000);

        // Blocking exec screenshot & shell_v2
        assert_eq!(dev.screenshot().unwrap(), b"\x89PNG\r\n\x1a\nraw\n");
        let v2 = dev.shell_v2("oneshot_mixed").unwrap();
        assert_eq!(v2.stdout, b"line1\nline2\ntail\x00bin\n");
        assert_eq!(v2.stderr, b"warn: something\n");
        assert_eq!(v2.exit_code, Some(42));

        // Blocking forward/reverse lifecycle & create_connection
        dev.forward("tcp:20001", "tcp:8001", false).unwrap();
        dev.forward_remove("tcp:20001").unwrap();
        dev.forward_remove_all().unwrap();

        dev.reverse("tcp:20002", "tcp:8002", false).unwrap();
        assert_eq!(dev.reverse_list().unwrap().len(), 1);
        dev.reverse_remove("tcp:20002").unwrap();
        dev.reverse_remove_all().unwrap();

        let mut sock = dev.create_connection(NetworkEndpoint::Tcp(7777)).unwrap();
        sock.write_all(b"hi").unwrap();
        let mut resp = String::new();
        sock.read_to_string(&mut resp).unwrap();
        assert_eq!(resp, "connected:tcp:7777:hi");
    })
    .await
    .unwrap();
}

fn png_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn png_chunk(chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + data.len());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(chunk_type);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&png_crc32(&crc_input).to_be_bytes());
    out
}

fn minimal_valid_png_1x1() -> Vec<u8> {
    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    // 1x1 8-bit RGB IHDR
    png.extend_from_slice(&png_chunk(
        b"IHDR",
        &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0],
    ));
    // Valid zlib stream containing one uncompressed DEFLATE block: filter=0, RGB(10, 20, 30)
    let idat = [
        0x78, 0x01, 0x01, 0x04, 0x00, 0xfb, 0xff, 0x00, 10, 20, 30, 0x00, 0x69, 0x00, 0x3d,
    ];
    png.extend_from_slice(&png_chunk(b"IDAT", &idat));
    png.extend_from_slice(&png_chunk(b"IEND", &[]));
    png
}

#[tokio::test]
async fn screenshot_strips_trailing_and_leading_stderr_noise_around_png() {
    let clean_png = minimal_valid_png_1x1();
    let mut noisy_png = Vec::new();
    noisy_png.extend_from_slice(b"WARNING: linker notice\n");
    noisy_png.extend_from_slice(&clean_png);
    noisy_png
        .extend_from_slice(b"FORTIFY: pthread_mutex_lock called on a destroyed mutex (0x705d9f)\n");

    let mut exec_payloads = HashMap::new();
    exec_payloads.insert("screencap -p".to_string(), noisy_png);

    let server = MockAdbServer::start(MockState {
        exec_payloads,
        ..Default::default()
    })
    .await;

    let device = AdbDevice::new("SER-PNG", server.addr);
    let result = device.screenshot().await.unwrap();
    assert_eq!(result, clean_png);
    assert!(result.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(result.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82]));

    #[cfg(feature = "image")]
    {
        let decoded = device.screenshot_image().await.unwrap();
        assert_eq!(decoded.dimensions(), (1, 1));
        assert_eq!(*decoded.get_pixel(0, 0), image::Rgb([10, 20, 30]));
    }

    #[cfg(feature = "blocking")]
    {
        let addr = server.addr;
        let expected = clean_png.clone();
        tokio::task::spawn_blocking(move || {
            let blk_dev = radb::blocking::AdbDevice::new("SER-PNG", addr);
            let blk_png = blk_dev.screenshot().unwrap();
            assert_eq!(blk_png, expected);
            #[cfg(feature = "image")]
            {
                let decoded = blk_dev.screenshot_image().unwrap();
                assert_eq!(decoded.dimensions(), (1, 1));
                assert_eq!(*decoded.get_pixel(0, 0), image::Rgb([10, 20, 30]));
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn device_get_features_uses_features_host_service() {
    let server = MockAdbServer::start(MockState::default()).await;
    let client = AdbClient::new(server.addr);

    let dev_sn = client.device("SER-FEAT");
    assert_eq!(
        dev_sn.get_features().await.unwrap(),
        "shell_v2,cmd,stat_v2,ls_v2"
    );

    let dev_tid = client.device_by_transport_id(42);
    assert_eq!(
        dev_tid.get_features().await.unwrap(),
        "shell_v2,cmd,stat_v2,ls_v2"
    );

    #[cfg(feature = "blocking")]
    {
        let addr = server.addr;
        tokio::task::spawn_blocking(move || {
            let blk = radb::blocking::AdbClient::new(addr);
            assert_eq!(
                blk.device("SER-FEAT").get_features().unwrap(),
                "shell_v2,cmd,stat_v2,ls_v2"
            );
            assert_eq!(
                blk.device_by_transport_id(42).get_features().unwrap(),
                "shell_v2,cmd,stat_v2,ls_v2"
            );
        })
        .await
        .unwrap();
    }

    let cmds = server.state.lock().unwrap().commands_seen.clone();
    assert!(cmds.contains(&"host-serial:SER-FEAT:features".to_string()));
    assert!(cmds.contains(&"host-transport-id:42:features".to_string()));
    assert!(!cmds.iter().any(|c| c.contains("get-features")));
}

#[tokio::test]
async fn sync_send_decodes_early_fail_frame_on_large_denied_push() {
    let mut fail_early = HashMap::new();
    fail_early.insert(
        "/system/__radb_denied_test__".to_string(),
        "couldn't create file: Read-only file system".to_string(),
    );

    let server = MockAdbServer::start(MockState {
        fail_push_early_for: fail_early,
        ..Default::default()
    })
    .await;

    // 2 MiB payload so writes will race/fail after the server immediately replies FAIL + shutdown
    let large_payload = vec![0x5a_u8; 2 * 1024 * 1024];

    let device = AdbDevice::new("SER-DENY", server.addr);
    let err = device
        .push_reader(
            Cursor::new(large_payload.clone()),
            "/system/__radb_denied_test__",
            0o644,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, AdbError::ProtocolError { .. }),
        "expected ProtocolError from early FAIL frame, got: {:?}",
        err
    );
    assert!(
        err.to_string().contains("Read-only file system"),
        "unexpected error message: {}",
        err
    );

    #[cfg(feature = "blocking")]
    {
        let addr = server.addr;
        tokio::task::spawn_blocking(move || {
            let blk_dev = radb::blocking::AdbDevice::new("SER-DENY", addr);
            let err = blk_dev
                .push_reader(
                    Cursor::new(large_payload),
                    "/system/__radb_denied_test__",
                    0o644,
                )
                .unwrap_err();
            assert!(
                matches!(err, AdbError::ProtocolError { .. }),
                "expected ProtocolError from early FAIL frame in blocking mode, got: {:?}",
                err
            );
            assert!(
                err.to_string().contains("Read-only file system"),
                "unexpected blocking error message: {}",
                err
            );
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn create_connection_unlistening_returns_structured_command_failed() {
    let mut fail_connect = HashMap::new();
    fail_connect.insert("tcp:39999".to_string(), "closed".to_string());
    fail_connect.insert(
        "localabstract:radb_unlistening".to_string(),
        "closed".to_string(),
    );
    fail_connect.insert(
        "localfilesystem:/data/local/tmp/radb_missing.sock".to_string(),
        "closed".to_string(),
    );

    let server = MockAdbServer::start(MockState {
        fail_connect_for: fail_connect,
        ..Default::default()
    })
    .await;

    let endpoints = [
        NetworkEndpoint::Tcp(39999),
        NetworkEndpoint::LocalAbstract("radb_unlistening".into()),
        NetworkEndpoint::LocalFilesystem("/data/local/tmp/radb_missing.sock".into()),
    ];

    let device = AdbDevice::new("SER-CLOSED", server.addr);
    for ep in &endpoints {
        let err = device.create_connection(ep.clone()).await.unwrap_err();
        match err {
            AdbError::CommandFailed { reason, .. } => assert_eq!(reason, "closed"),
            other => panic!("expected CommandFailed for {:?}, got {:?}", ep, other),
        }
    }

    #[cfg(feature = "blocking")]
    {
        let addr = server.addr;
        let eps = endpoints.to_vec();
        tokio::task::spawn_blocking(move || {
            let blk_dev = radb::blocking::AdbDevice::new("SER-CLOSED", addr);
            for ep in eps {
                let err = blk_dev.create_connection(ep.clone()).unwrap_err();
                match err {
                    AdbError::CommandFailed { reason, .. } => assert_eq!(reason, "closed"),
                    other => panic!(
                        "expected CommandFailed in blocking mode for {:?}, got {:?}",
                        ep, other
                    ),
                }
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn shell_v2_sessions_have_no_idle_read_timeout_when_connect_timeout_configured() {
    let server = MockAdbServer::start(MockState::default()).await;
    let short_connect_timeout = std::time::Duration::from_millis(150);

    // Async: connect_timeout=150ms must NOT interrupt a 450ms silent idle gap in shell_v2_session
    let client = AdbClient::connect_with_timeout(server.addr, short_connect_timeout)
        .await
        .unwrap();
    let device = client.device("SER-IDLE");
    let mut session = device.shell_v2_session("idle_echo").await.unwrap();
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ShellV2Event::Stdout(b"before\n".to_vec()))
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ShellV2Event::Stdout(b"after\n".to_vec()))
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ShellV2Event::Exit(0))
    );
    assert_eq!(session.next_event().await.unwrap(), None);

    // Blocking: connect_timeout=150ms must NOT impose a read timeout on BlockingShellV2Session
    #[cfg(feature = "blocking")]
    {
        let addr = server.addr;
        tokio::task::spawn_blocking(move || {
            let blk_client =
                radb::blocking::AdbClient::connect_with_timeout(addr, short_connect_timeout)
                    .unwrap();
            let blk_dev = blk_client.device("SER-IDLE");
            let mut blk_session = blk_dev.shell_v2_session("idle_echo").unwrap();
            assert_eq!(
                blk_session.next_event().unwrap(),
                Some(ShellV2Event::Stdout(b"before\n".to_vec()))
            );
            assert_eq!(
                blk_session.next_event().unwrap(),
                Some(ShellV2Event::Stdout(b"after\n".to_vec()))
            );
            assert_eq!(
                blk_session.next_event().unwrap(),
                Some(ShellV2Event::Exit(0))
            );
            assert_eq!(blk_session.next_event().unwrap(), None);
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn real_adbd_framing_forward_double_okay_reverse_single_okay_list_and_sync_stat() {
    let mut stat_entries = HashMap::new();
    stat_entries.insert(
        "/data/local/tmp/sample.bin".to_string(),
        (0o100_777, 266_240, 1_700_000_123),
    );

    let server = MockAdbServer::start(MockState {
        forward_double_okay_port: true,
        reverse_double_okay: true,
        reverse_single_okay_list: true,
        sync_stat_entries: stat_entries,
        ..Default::default()
    })
    .await;

    let device = AdbDevice::new("SER-REAL", server.addr);

    // Real ADB server sends OKAYOKAY0005<port> on forward and OKAYOKAY on killforward*
    device
        .forward("tcp:61058", "tcp:38902", false)
        .await
        .unwrap();
    assert_eq!(device.forward_list().await.unwrap().len(), 1);
    device.forward_remove("tcp:61058").await.unwrap();
    device
        .forward("tcp:61059", "tcp:38902", false)
        .await
        .unwrap();
    device.forward_remove_all().await.unwrap();
    assert!(device.forward_list().await.unwrap().is_empty());

    // Real Android 15 adbd sends OKAYOKAY0005<port> on reverse:forward and single-OKAY on reverse:list-forward
    device
        .reverse("tcp:38911", "tcp:38912", false)
        .await
        .unwrap();
    let revs = device.reverse_list().await.unwrap();
    assert_eq!(
        revs,
        vec![ReverseItem::new("UsbFfs", "tcp:38911", "tcp:38912")]
    );
    device.reverse_remove("tcp:38911").await.unwrap();
    assert!(device.reverse_list().await.unwrap().is_empty());
    device
        .reverse("localabstract:radb_rev_test", "tcp:38913", false)
        .await
        .unwrap();
    device.reverse_remove_all().await.unwrap();
    assert!(device.reverse_list().await.unwrap().is_empty());

    // sync:STAT existing & non-existent
    let info = device.stat("/data/local/tmp/sample.bin").await.unwrap();
    assert_eq!(info.mode, 0o100_777);
    assert_eq!(info.size, 266_240);
    assert_eq!(info.mtime, 1_700_000_123);
    assert!(device.exists("/data/local/tmp/sample.bin").await.unwrap());
    assert!(!device
        .exists("/data/local/tmp/does_not_exist")
        .await
        .unwrap());

    #[cfg(feature = "blocking")]
    {
        let addr = server.addr;
        tokio::task::spawn_blocking(move || {
            let blk = radb::blocking::AdbDevice::new("SER-REAL", addr);
            blk.forward("tcp:61060", "tcp:38902", false).unwrap();
            blk.forward_remove("tcp:61060").unwrap();
            blk.reverse("tcp:38921", "tcp:38922", false).unwrap();
            assert_eq!(blk.reverse_list().unwrap().len(), 1);
            blk.reverse_remove_all().unwrap();
            assert!(blk.reverse_list().unwrap().is_empty());
            let info = blk.stat("/data/local/tmp/sample.bin").unwrap();
            assert_eq!(info.size, 266_240);
            assert_eq!(info.mtime, 1_700_000_123);
            assert!(!blk.exists("/data/local/tmp/does_not_exist").unwrap());
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn async_push_pull_with_progress_and_cancel_semantics() {
    let payload: Vec<u8> = (0..150_000_usize).map(|i| (i % 251) as u8).collect();
    let mut stat_entries = HashMap::new();
    stat_entries.insert(
        "/data/local/tmp/big.bin".to_string(),
        (0o100_644, payload.len() as u32, 1_700_000_000),
    );
    stat_entries.insert(
        "/data/local/tmp/link.bin".to_string(),
        (0o120_777, 18, 1_700_000_000),
    );
    let server = MockAdbServer::start(MockState {
        sync_stat_entries: stat_entries,
        sync_recv_payload: Some(payload.clone()),
        ..Default::default()
    })
    .await;
    let device = AdbDevice::new("SER-PROG", server.addr);
    let dir = tempfile::tempdir().unwrap();

    // push_with_progress: per-chunk progress, total from local file size.
    let local = dir.path().join("big.bin");
    tokio::fs::write(&local, &payload).await.unwrap();
    let mut seen = Vec::new();
    let written = device
        .push_with_progress(&local, "/data/local/tmp/big.bin", |p| {
            seen.push(p);
            true
        })
        .await
        .unwrap();
    assert_eq!(written, payload.len());
    assert_eq!(seen.first().unwrap().transferred, 0);
    assert_eq!(seen.last().unwrap().transferred, payload.len() as u64);
    assert_eq!(seen.last().unwrap().total, Some(payload.len() as u64));
    assert_eq!(seen.last().unwrap().percent(), Some(100.0));

    // push cancel at 0: no SEND frame reaches the mock, nothing recorded.
    let pushes_before = server.state.lock().unwrap().pushes.len();
    let err = device
        .push_with_progress(&local, "/data/local/tmp/never.bin", |_p| false)
        .await
        .unwrap_err();
    assert!(matches!(err, AdbError::Cancelled { transferred: 0 }));
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(server.state.lock().unwrap().pushes.len(), pushes_before);

    // pull_with_progress: total from STAT (regular file).
    let dest = dir.path().join("pulled.bin");
    let mut seen = Vec::new();
    let pulled = device
        .pull_with_progress("/data/local/tmp/big.bin", &dest, |p| {
            seen.push(p);
            true
        })
        .await
        .unwrap();
    assert_eq!(pulled, payload.len());
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), payload);
    assert!(seen.iter().all(|p| p.total == Some(payload.len() as u64)));
    assert_eq!(seen.last().unwrap().percent(), Some(100.0));

    // pull of a symlink: STAT size is the link target length, total None.
    let dest = dir.path().join("link.bin");
    let mut seen = Vec::new();
    device
        .pull_with_progress("/data/local/tmp/link.bin", &dest, |p| {
            seen.push(p);
            true
        })
        .await
        .unwrap();
    assert!(seen.iter().all(|p| p.total.is_none()));

    // pull with no STAT entry (mode 0): total None.
    let dest = dir.path().join("missing-stat.bin");
    let mut seen = Vec::new();
    device
        .pull_with_progress("/data/local/tmp/unknown.bin", &dest, |p| {
            seen.push(p);
            true
        })
        .await
        .unwrap();
    assert!(seen.iter().all(|p| p.total.is_none()));

    // pull cancel at 0: no local file created.
    let dest = dir.path().join("never-pulled.bin");
    let err = device
        .pull_with_progress("/data/local/tmp/big.bin", &dest, |_p| false)
        .await
        .unwrap_err();
    assert!(matches!(err, AdbError::Cancelled { transferred: 0 }));
    assert!(!dest.exists());

    // pull mid-transfer cancel: partial file left, transferred reported.
    let dest = dir.path().join("partial.bin");
    let err = device
        .pull_with_progress("/data/local/tmp/big.bin", &dest, |p| p.transferred == 0)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        AdbError::Cancelled { transferred } if transferred == SYNC_DATA_MAX as u64
    ));
    assert_eq!(
        tokio::fs::metadata(&dest).await.unwrap().len(),
        SYNC_DATA_MAX as u64
    );
}

#[cfg(feature = "blocking")]
#[tokio::test]
async fn blocking_push_pull_with_progress_and_cancel_semantics() {
    let payload: Vec<u8> = (0..150_000_usize).map(|i| (i % 251) as u8).collect();
    let mut stat_entries = HashMap::new();
    stat_entries.insert(
        "/data/local/tmp/big.bin".to_string(),
        (0o100_644, payload.len() as u32, 1_700_000_000),
    );
    stat_entries.insert(
        "/data/local/tmp/link.bin".to_string(),
        (0o120_777, 18, 1_700_000_000),
    );
    let server = MockAdbServer::start(MockState {
        sync_stat_entries: stat_entries,
        sync_recv_payload: Some(payload.clone()),
        ..Default::default()
    })
    .await;
    let addr = server.addr;
    let payload_clone = payload.clone();
    tokio::task::spawn_blocking(move || {
        let device = radb::blocking::AdbDevice::new("SER-PROG", addr);
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("big.bin");
        std::fs::write(&local, &payload_clone).unwrap();

        // push_with_progress (also proves non-Send captures compile:
        // Rc is not Send, blocking callbacks must accept it).
        let counter = std::rc::Rc::new(std::cell::Cell::new(0_u64));
        let counter_clone = std::rc::Rc::clone(&counter);
        let written = device
            .push_with_progress(&local, "/data/local/tmp/big.bin", move |p| {
                counter_clone.set(p.transferred);
                true
            })
            .unwrap();
        assert_eq!(written, payload_clone.len());
        assert_eq!(counter.get(), payload_clone.len() as u64);

        // push cancel at 0.
        let err = device
            .push_with_progress(&local, "/data/local/tmp/never.bin", |_p| false)
            .unwrap_err();
        assert!(matches!(err, AdbError::Cancelled { transferred: 0 }));

        // pull_with_progress: STAT total for regular file.
        let dest = dir.path().join("pulled.bin");
        let mut seen = Vec::new();
        let pulled = device
            .pull_with_progress("/data/local/tmp/big.bin", &dest, |p| {
                seen.push(p);
                true
            })
            .unwrap();
        assert_eq!(pulled, payload_clone.len());
        assert_eq!(std::fs::read(&dest).unwrap(), payload_clone);
        assert!(seen
            .iter()
            .all(|p| p.total == Some(payload_clone.len() as u64)));
        assert_eq!(seen.last().unwrap().percent(), Some(100.0));

        // symlink STAT: total None.
        let dest = dir.path().join("link.bin");
        let mut seen = Vec::new();
        device
            .pull_with_progress("/data/local/tmp/link.bin", &dest, |p| {
                seen.push(p);
                true
            })
            .unwrap();
        assert!(seen.iter().all(|p| p.total.is_none()));

        // missing STAT entry: total None.
        let dest = dir.path().join("missing-stat.bin");
        let mut seen = Vec::new();
        device
            .pull_with_progress("/data/local/tmp/unknown.bin", &dest, |p| {
                seen.push(p);
                true
            })
            .unwrap();
        assert!(seen.iter().all(|p| p.total.is_none()));

        // cancel at 0: no local file.
        let dest = dir.path().join("never-pulled.bin");
        let err = device
            .pull_with_progress("/data/local/tmp/big.bin", &dest, |_p| false)
            .unwrap_err();
        assert!(matches!(err, AdbError::Cancelled { transferred: 0 }));
        assert!(!dest.exists());

        // mid-transfer cancel: partial file, transferred reported.
        let dest = dir.path().join("partial.bin");
        let err = device
            .pull_with_progress("/data/local/tmp/big.bin", &dest, |p| p.transferred == 0)
            .unwrap_err();
        assert!(matches!(
            err,
            AdbError::Cancelled { transferred } if transferred == SYNC_DATA_MAX as u64
        ));
        assert_eq!(
            std::fs::metadata(&dest).unwrap().len(),
            SYNC_DATA_MAX as u64
        );
    })
    .await
    .unwrap();

    // Only the successful push was recorded; cancel-at-0 sent no SEND.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let pushes = server.state.lock().unwrap().pushes.clone();
    assert_eq!(pushes.len(), 1);
    assert_eq!(pushes[0].payload, payload);
}
