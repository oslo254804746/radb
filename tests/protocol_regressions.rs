use radb::beans::DeviceState;
#[cfg(feature = "blocking")]
use radb::protocols::blocking::AdbProtocol as BlockingAdbProtocol;
use radb::protocols::tokio_async::AdbProtocol as AsyncAdbProtocol;

#[cfg(unix)]
fn failing_status() -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(1 << 8)
}

#[cfg(windows)]
fn failing_status() -> std::process::ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(1)
}

#[test]
fn reverse_command_uses_reverse_service_and_semicolon_payload() {
    assert_eq!(
        radb::client::common::build_reverse_command("tcp:8080", "tcp:9090", false),
        "reverse:forward:tcp:8080;tcp:9090"
    );
    assert_eq!(
        radb::client::common::build_reverse_command("tcp:8080", "tcp:9090", true),
        "reverse:forward:norebind:tcp:8080;tcp:9090"
    );
    assert_eq!(
        radb::client::common::build_reverse_list_command(),
        "reverse:list-forward"
    );
    assert_eq!(
        radb::client::common::build_reverse_remove_command("tcp:8080"),
        "reverse:killforward:tcp:8080"
    );
    assert_eq!(
        radb::client::common::build_reverse_remove_all_command(),
        "reverse:killforward-all"
    );
}

#[test]
fn forward_command_uses_forward_service_and_semicolon_payload() {
    assert_eq!(
        radb::client::common::build_forward_command("tcp:8080", "tcp:9090", true),
        "forward:norebind:tcp:8080;tcp:9090"
    );
    assert_eq!(
        radb::client::common::build_forward_remove_command("tcp:8080"),
        "killforward:tcp:8080"
    );
    assert_eq!(
        radb::client::common::build_forward_remove_all_command(),
        "killforward-all"
    );
}

#[test]
fn transport_prefix_supports_u64_transport_id_and_correct_switch_format() {
    assert_eq!(
        radb::client::common::build_transport_prefix(Some("SN123"), None, None).unwrap(),
        "host:transport:SN123"
    );
    assert_eq!(
        radb::client::common::build_transport_prefix(None, Some(512), None).unwrap(),
        "host:transport-id:512"
    );
    assert_eq!(
        radb::client::common::build_transport_prefix(
            Some("SN123"),
            None,
            Some("killforward:tcp:8080")
        )
        .unwrap(),
        "host-serial:SN123:killforward:tcp:8080"
    );
    assert_eq!(
        radb::client::common::build_transport_prefix(
            None,
            Some(9_000_000_001),
            Some("killforward:tcp:8080"),
        )
        .unwrap(),
        "host-transport-id:9000000001:killforward:tcp:8080"
    );
    assert!(radb::client::common::build_transport_prefix(None, None, None).is_err());
    assert!(radb::client::common::build_transport_prefix(Some(""), None, None).is_err());
}

#[test]
fn adb_output_failure_is_error() {
    let err = radb::client::common::adb_output_to_result(failing_status(), "", "bad").unwrap_err();
    assert!(err.to_string().contains("bad"));
}

#[test]
fn parse_device_list_preserves_serial_and_state() {
    let entries = radb::client::common::parse_device_list(
        "emulator-5554\tdevice\n192.168.0.2:5555 offline\n",
    );

    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].serial, "emulator-5554");
    assert_eq!(entries[0].state.as_deref(), Some("device"));
    assert_eq!(entries[1].serial, "192.168.0.2:5555");
    assert_eq!(entries[1].state.as_deref(), Some("offline"));
}

#[test]
fn parse_device_long_list_handles_u64_transport_id_and_all_states() {
    let output = "\
emulator-5554          device product:sdk_gphone model:Pixel_8 device:emu64a transport_id:256
192.168.1.50:5555      offline transport_id:4294967299
USB_UNAUTH             unauthorized usb:1-1.2 transport_id:300
BOOT_01                bootloader usb:1-2 transport_id:301
REC_01                 recovery usb:1-3 transport_id:302
SIDE_01                sideload usb:1-4 transport_id:303
NOPM_01                no permissions (missing udev rules?) usb:1-5 transport_id:304
";
    let parsed = radb::client::common::parse_device_long_list(output);
    assert_eq!(parsed.len(), 7);

    assert_eq!(parsed[0].serial, "emulator-5554");
    assert_eq!(parsed[0].state, DeviceState::Device);
    assert_eq!(parsed[0].product.as_deref(), Some("sdk_gphone"));
    assert_eq!(parsed[0].model.as_deref(), Some("Pixel_8"));
    assert_eq!(parsed[0].device.as_deref(), Some("emu64a"));
    assert_eq!(parsed[0].transport_id, Some(256));

    assert_eq!(parsed[1].state, DeviceState::Offline);
    assert_eq!(parsed[1].transport_id, Some(4_294_967_299));

    assert_eq!(parsed[2].state, DeviceState::Unauthorized);
    assert_eq!(parsed[2].usb.as_deref(), Some("1-1.2"));
    assert_eq!(parsed[2].transport_id, Some(300));

    assert_eq!(parsed[3].state, DeviceState::Bootloader);
    assert_eq!(parsed[4].state, DeviceState::Recovery);
    assert_eq!(parsed[5].state, DeviceState::Unknown("sideload".into()));
    assert_eq!(
        parsed[6].state,
        DeviceState::Unknown("no permissions (missing udev rules?)".into())
    );
    assert_eq!(parsed[6].usb.as_deref(), Some("1-5"));
    assert_eq!(parsed[6].transport_id, Some(304));
}

#[tokio::test]
async fn async_read_response_rejects_short_length_prefix() {
    let mut cursor = std::io::Cursor::new(b"00".to_vec());
    let result = AsyncAdbProtocol::read_response(&mut cursor).await;
    assert!(result.is_err());
}

#[test]
#[cfg(feature = "blocking")]
fn read_response_rejects_short_length_prefix() {
    let mut cursor = std::io::Cursor::new(b"00".to_vec());
    let result = BlockingAdbProtocol::read_response(&mut cursor);
    assert!(result.is_err());
}

#[test]
#[cfg(feature = "blocking")]
fn read_string_rejects_short_fixed_size_payload() {
    let mut cursor = std::io::Cursor::new(b"ab".to_vec());
    let result = BlockingAdbProtocol::read_string(&mut cursor, 4);
    assert!(result.is_err());
}

#[test]
fn encode_path_command_uses_little_endian_path_length() {
    let encoded =
        radb::sync_protocol::encode_path_command(radb::sync_protocol::ID_RECV, "/sdcard/a.bin");

    assert_eq!(&encoded[0..4], b"RECV");
    assert_eq!(
        u32::from_le_bytes(encoded[4..8].try_into().unwrap()),
        "/sdcard/a.bin".len() as u32
    );
    assert_eq!(&encoded[8..], b"/sdcard/a.bin");
}

#[test]
fn recv_frame_preserves_binary_data() {
    let mut frame = Vec::new();
    frame.extend_from_slice(b"DATA");
    frame.extend_from_slice(&(5_u32).to_le_bytes());
    frame.extend_from_slice(&[0x00, 0xff, b'A', b'\n', 0x80]);

    let mut cursor = std::io::Cursor::new(frame);
    let parsed = radb::sync_protocol::read_recv_frame(&mut cursor).unwrap();

    assert_eq!(
        parsed,
        radb::sync_protocol::RecvFrame::Data(vec![0x00, 0xff, b'A', b'\n', 0x80])
    );
}

#[test]
fn recv_frame_done_has_no_payload() {
    let mut frame = Vec::new();
    frame.extend_from_slice(b"DONE");
    frame.extend_from_slice(&(0_u32).to_le_bytes());

    let mut cursor = std::io::Cursor::new(frame);
    let parsed = radb::sync_protocol::read_recv_frame(&mut cursor).unwrap();

    assert_eq!(parsed, radb::sync_protocol::RecvFrame::Done);
}

#[test]
fn recv_frame_done_ignores_length_field() {
    let mut frame = Vec::new();
    frame.extend_from_slice(b"DONE");
    frame.extend_from_slice(&(1_700_000_000_u32).to_le_bytes());

    let mut cursor = std::io::Cursor::new(frame);
    let parsed = radb::sync_protocol::read_recv_frame(&mut cursor).unwrap();

    assert_eq!(parsed, radb::sync_protocol::RecvFrame::Done);
    assert_eq!(cursor.position(), 8);
}

#[test]
fn parse_file_info_rejects_short_buffers() {
    let err = radb::beans::parse_file_info(vec![1, 2, 3], "/tmp/a").unwrap_err();
    assert!(err.to_string().contains("short"));
}

#[tokio::test]
async fn async_connect_reports_connection_failures() {
    match radb::AdbClient::connect("127.0.0.1:0").await {
        Ok(_) => panic!("connect unexpectedly succeeded"),
        Err(err) => assert!(matches!(err, radb::AdbError::Io(_))),
    }
}

#[cfg(feature = "blocking")]
#[test]
fn blocking_connect_reports_connection_failures() {
    match radb::blocking::AdbClient::connect("127.0.0.1:0") {
        Ok(_) => panic!("connect unexpectedly succeeded"),
        Err(err) => assert!(matches!(err, radb::AdbError::Io(_))),
    }
}
