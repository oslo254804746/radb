use crate::beans::{AppInfo, DeviceLong, DeviceShort, DeviceState, ForwardItem, ReverseItem};
use crate::errors::{AdbError, AdbResult};
use chrono::{DateTime, NaiveDateTime, Utc};
use once_cell::sync::Lazy;
use regex::Regex;
use std::process::{ExitStatus, Output};

static IP_REGEXES: Lazy<Vec<Regex>> = Lazy::new(|| {
    [
        r"inet\s+addr:([\d.]+)",
        r"inet\s+([\d.]+)/\d+",
        r"inet\s+([\d.]+)\s+netmask",
    ]
    .into_iter()
    .filter_map(|pattern| Regex::new(pattern).ok())
    .collect()
});

static VERSION_NAME_REGEX: Lazy<Option<Regex>> =
    Lazy::new(|| Regex::new(r"versionName=(\S+)").ok());
static VERSION_CODE_REGEX: Lazy<Option<Regex>> =
    Lazy::new(|| Regex::new(r"versionCode=(\d+)").ok());
static SIGNATURE_REGEX: Lazy<Option<Regex>> =
    Lazy::new(|| Regex::new(r"PackageSignatures\{[^}]*\[([^]]+)]").ok());
static FLAGS_REGEX: Lazy<Option<Regex>> =
    Lazy::new(|| Regex::new(r"pkgFlags=\[\s*([^]]+)\s*]").ok());
static FIRST_INSTALL_REGEX: Lazy<Option<Regex>> =
    Lazy::new(|| Regex::new(r"firstInstallTime=([\d-]+\s+[:\d]+)").ok());
static LAST_UPDATE_REGEX: Lazy<Option<Regex>> =
    Lazy::new(|| Regex::new(r"lastUpdateTime=([\d-]+\s+[:\d]+)").ok());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceListEntry {
    pub serial: String,
    pub state: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceTextCommand {
    State,
    SerialNo,
    DevPath,
    Features,
    SdkVersion,
    AndroidVersion,
    DeviceModel,
    DeviceBrand,
    DeviceManufacturer,
    DeviceProduct,
    DeviceAbi,
}

impl DeviceTextCommand {
    pub fn transport_command(&self) -> Option<&'static str> {
        match self {
            DeviceTextCommand::State => Some("get-state"),
            DeviceTextCommand::SerialNo => Some("get-serialno"),
            DeviceTextCommand::DevPath => Some("get-devpath"),
            DeviceTextCommand::Features => Some("features"),
            _ => None,
        }
    }

    pub fn shell_args(&self) -> Option<&'static [&'static str]> {
        match self {
            DeviceTextCommand::SdkVersion => Some(&["getprop", "ro.build.version.sdk"]),
            DeviceTextCommand::AndroidVersion => Some(&["getprop", "ro.build.version.release"]),
            DeviceTextCommand::DeviceModel => Some(&["getprop", "ro.product.model"]),
            DeviceTextCommand::DeviceBrand => Some(&["getprop", "ro.product.brand"]),
            DeviceTextCommand::DeviceManufacturer => Some(&["getprop", "ro.product.manufacturer"]),
            DeviceTextCommand::DeviceProduct => Some(&["getprop", "ro.product.product"]),
            DeviceTextCommand::DeviceAbi => Some(&["getprop", "ro.product.cpu.abi"]),
            _ => None,
        }
    }

    pub fn trim_output(&self) -> bool {
        self.shell_args().is_some()
    }
}

pub fn build_forward_command(local: &str, remote: &str, norebind: bool) -> String {
    if norebind {
        format!("forward:norebind:{};{}", local, remote)
    } else {
        format!("forward:{};{}", local, remote)
    }
}

pub fn build_forward_remove_command(local: &str) -> String {
    format!("killforward:{}", local)
}

pub fn build_forward_remove_all_command() -> &'static str {
    "killforward-all"
}

pub fn build_reverse_command(remote: &str, local: &str, norebind: bool) -> String {
    if norebind {
        format!("reverse:forward:norebind:{};{}", remote, local)
    } else {
        format!("reverse:forward:{};{}", remote, local)
    }
}

pub fn build_reverse_list_command() -> &'static str {
    "reverse:list-forward"
}

pub fn build_reverse_remove_command(remote: &str) -> String {
    format!("reverse:killforward:{}", remote)
}

pub fn build_reverse_remove_all_command() -> &'static str {
    "reverse:killforward-all"
}

pub fn build_uninstall_command(package_name: &str) -> [&str; 3] {
    ["pm", "uninstall", package_name]
}

pub fn build_transport_prefix(
    serial: Option<&str>,
    transport_id: Option<u64>,
    command: Option<&str>,
) -> AdbResult<String> {
    let serial = serial.filter(|s| !s.is_empty());
    match (serial, transport_id, command) {
        (_, Some(id), Some(command)) => Ok(format!("host-transport-id:{}:{}", id, command)),
        (Some(serial), None, Some(command)) => Ok(format!("host-serial:{}:{}", serial, command)),
        (_, Some(id), None) => Ok(format!("host:transport-id:{}", id)),
        (Some(serial), None, None) => Ok(format!("host:transport:{}", serial)),
        (None, None, _) => Err(AdbError::protocol_error(
            "TransportID and Serial cannot both be None",
        )),
    }
}

pub fn parse_device_list(lines: &str) -> Vec<DeviceListEntry> {
    lines
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Some((serial, state)) = trimmed.split_once('\t') {
                let serial = serial.trim();
                if serial.is_empty() {
                    return None;
                }
                let state_str = state.trim();
                let state = if state_str.is_empty() {
                    None
                } else {
                    Some(state_str.to_string())
                };
                Some(DeviceListEntry {
                    serial: serial.to_string(),
                    state,
                })
            } else {
                let mut parts = trimmed.split_whitespace();
                let serial = parts.next()?.to_string();
                let state = parts.next().map(str::to_string);
                Some(DeviceListEntry { serial, state })
            }
        })
        .collect()
}

/// Parse `host:devices` / `host:track-devices` output into typed `DeviceShort` entries.
pub fn parse_device_short_list(lines: &str) -> Vec<DeviceShort> {
    lines
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Some((serial, state)) = trimmed.split_once('\t') {
                let serial = serial.trim();
                if serial.is_empty() {
                    return None;
                }
                Some(DeviceShort::new(serial, DeviceState::parse(state)))
            } else {
                let mut parts = trimmed.split_whitespace();
                let serial = parts.next()?;
                let rest: Vec<&str> = parts.collect();
                let state_str = rest.join(" ");
                Some(DeviceShort::new(serial, DeviceState::parse(&state_str)))
            }
        })
        .collect()
}

fn is_device_long_metadata_token(token: &str) -> bool {
    matches!(
        token.split_once(':'),
        Some(("usb" | "product" | "model" | "device" | "transport_id", _))
    )
}

/// Parse `host:devices-l` / `host:track-devices-l` output into typed `DeviceLong` entries
/// preserving `DeviceState`, `usb`, `product`, `model`, `device`, and `transport_id: Option<u64>`.
pub fn parse_device_long_list(lines: &str) -> Vec<DeviceLong> {
    lines
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }

            let tokens: Vec<&str> = trimmed.split_whitespace().collect();
            let serial = (*tokens.first()?).to_string();

            let mut idx = 1;
            let mut state_tokens = Vec::new();
            while idx < tokens.len() && !is_device_long_metadata_token(tokens[idx]) {
                let token = tokens[idx];
                state_tokens.push(token);
                idx += 1;
                // Standard single-word ADB states end immediately; multi-word states such as
                // "no permissions (...)" continue until the first metadata key:value token.
                if state_tokens.len() == 1 && !token.eq_ignore_ascii_case("no") {
                    break;
                }
            }

            let state = DeviceState::parse(&state_tokens.join(" "));
            let mut usb = None;
            let mut product = None;
            let mut model = None;
            let mut device = None;
            let mut transport_id = None;

            for token in &tokens[idx..] {
                if let Some((key, value)) = token.split_once(':') {
                    match key {
                        "usb" => usb = Some(value.to_string()),
                        "product" => product = Some(value.to_string()),
                        "model" => model = Some(value.to_string()),
                        "device" => device = Some(value.to_string()),
                        "transport_id" => match value.parse::<u64>() {
                            Ok(id) => transport_id = Some(id),
                            Err(err) => {
                                log::warn!(
                                    "Failed to parse transport_id '{}' for device '{}': {}",
                                    value,
                                    serial,
                                    err
                                );
                            }
                        },
                        _ => {}
                    }
                }
            }

            Some(DeviceLong {
                serial,
                state,
                usb,
                product,
                model,
                device,
                transport_id,
            })
        })
        .collect()
}

pub fn adb_output_to_result(status: ExitStatus, stdout: &str, stderr: &str) -> AdbResult<String> {
    if status.success() {
        Ok(stdout.to_string())
    } else {
        let reason = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        Err(AdbError::command_failed("adb", reason))
    }
}

pub fn command_output_to_result(command: &[&str], output: Output) -> AdbResult<String> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() {
        Ok(stdout.to_string())
    } else {
        let reason = if stderr.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            stderr.trim().to_string()
        };
        Err(AdbError::command_failed(command.join(" "), reason))
    }
}

pub fn extract_forward_item_from_output(output: &str) -> Vec<ForwardItem> {
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 {
                Some(ForwardItem::new(parts[0], parts[1], parts[2]))
            } else {
                log::warn!("Invalid forward list line: {}", line);
                None
            }
        })
        .collect()
}

pub fn extract_reverse_item_from_output(output: &str) -> Vec<ReverseItem> {
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 {
                Some(ReverseItem::new(parts[0], parts[1], parts[2]))
            } else if parts.len() == 2 {
                Some(ReverseItem::new("", parts[0], parts[1]))
            } else {
                log::warn!("Invalid reverse list line: {}", line);
                None
            }
        })
        .collect()
}

pub fn is_valid_ipv4(ip: &str) -> bool {
    let mut parts = ip.split('.');
    let valid_parts = parts
        .by_ref()
        .take(4)
        .all(|part| !part.is_empty() && part.parse::<u8>().is_ok());
    valid_parts && parts.next().is_none() && ip.split('.').count() == 4
}

pub fn extract_ip_from_output(output: &str) -> Option<String> {
    for regex in IP_REGEXES.iter() {
        if let Some(captures) = regex.captures(output) {
            if let Some(ip_match) = captures.get(1) {
                let ip = ip_match.as_str();
                if is_valid_ipv4(ip) {
                    return Some(ip.to_string());
                }
            }
        }
    }
    None
}

pub fn extract_port_from_tcp_spec(tcp_spec: &str) -> Option<u16> {
    tcp_spec.strip_prefix("tcp:")?.parse().ok()
}

pub fn escape_shell_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }

    if !arg.chars().any(|c| " \"'\\$`(){}[]|&;<>?*~".contains(c)) {
        return arg.to_string();
    }

    let mut escaped = String::with_capacity(arg.len() + 10);
    escaped.push('"');

    for c in arg.chars() {
        match c {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '$' => escaped.push_str("\\$"),
            '`' => escaped.push_str("\\`"),
            _ => escaped.push(c),
        }
    }

    escaped.push('"');
    escaped
}

pub fn extract_app_version_info(output: &str, app_info: &mut AppInfo) {
    if let Some(version_name_regex) = VERSION_NAME_REGEX.as_ref() {
        if let Some(cap) = version_name_regex.captures(output) {
            if let Some(version_name) = cap.get(1) {
                app_info.version_name = Some(version_name.as_str().to_string());
            }
        }
    }

    if let Some(version_code_regex) = VERSION_CODE_REGEX.as_ref() {
        if let Some(cap) = version_code_regex.captures(output) {
            if let Some(version_code) = cap.get(1) {
                if let Ok(code) = version_code.as_str().parse::<u32>() {
                    app_info.version_code = Some(code);
                }
            }
        }
    }
}

pub fn extract_app_signature(output: &str, app_info: &mut AppInfo) {
    if let Some(signature_regex) = SIGNATURE_REGEX.as_ref() {
        if let Some(cap) = signature_regex.captures(output) {
            if let Some(signature) = cap.get(1) {
                app_info.signature = Some(signature.as_str().to_string());
            }
        }
    }
}

pub fn extract_app_flags(output: &str, app_info: &mut AppInfo) {
    if let Some(flags_regex) = FLAGS_REGEX.as_ref() {
        if let Some(cap) = flags_regex.captures(output) {
            if let Some(flags_str) = cap.get(1) {
                app_info.flags = flags_str
                    .as_str()
                    .split_whitespace()
                    .map(str::to_string)
                    .collect();
            }
        }
    }
}

pub fn extract_app_timestamps(output: &str, app_info: &mut AppInfo) {
    if let Some(first_install_regex) = FIRST_INSTALL_REGEX.as_ref() {
        if let Some(cap) = first_install_regex.captures(output) {
            if let Some(time_str) = cap.get(1) {
                app_info.first_install_time = parse_android_datetime(time_str.as_str());
            }
        }
    }

    if let Some(last_update_regex) = LAST_UPDATE_REGEX.as_ref() {
        if let Some(cap) = last_update_regex.captures(output) {
            if let Some(time_str) = cap.get(1) {
                app_info.last_update_time = parse_android_datetime(time_str.as_str());
            }
        }
    }
}

pub fn populate_app_info(package_name: &str, output: &str) -> AppInfo {
    let mut app_info = AppInfo::new(package_name);
    extract_app_version_info(output, &mut app_info);
    extract_app_signature(output, &mut app_info);
    extract_app_flags(output, &mut app_info);
    extract_app_timestamps(output, &mut app_info);
    app_info
}

fn parse_android_datetime(input: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(input, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|naive| DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc))
}

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Extract the clean PNG byte slice (`\x89PNG\r\n\x1a\n` through the `IEND` chunk)
/// from raw `exec:screencap -p` output.
///
/// Android's `exec:` service merges stdout and stderr onto one socket stream, so
/// device-side warnings or teardown messages (for example Bionic `FORTIFY:` lines)
/// can be prepended before the PNG signature or appended after the `IEND` chunk.
/// When a valid PNG chunk chain (`IHDR` .. `IEND`) is present, leading and trailing
/// non-PNG bytes are stripped; otherwise `bytes` is returned unchanged.
pub fn sanitize_png_bytes(mut bytes: Vec<u8>) -> Vec<u8> {
    let mut search_from = 0;
    while let Some(rel) = bytes[search_from..]
        .windows(PNG_SIGNATURE.len())
        .position(|w| w == PNG_SIGNATURE)
    {
        let start = search_from + rel;
        if let Some(end) = find_valid_png_end(&bytes, start) {
            if start == 0 {
                bytes.truncate(end);
                return bytes;
            }
            return bytes[start..end].to_vec();
        }
        search_from = start + 1;
    }
    bytes
}

fn find_valid_png_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut pos = start.checked_add(PNG_SIGNATURE.len())?;
    let mut seen_ihdr = false;

    while let Some(header_end) = pos.checked_add(12) {
        if header_end > bytes.len() {
            break;
        }
        let chunk_len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().ok()?) as usize;
        let chunk_type = &bytes[pos + 4..pos + 8];
        let next_pos = header_end.checked_add(chunk_len)?;
        if next_pos > bytes.len() {
            return None;
        }

        if !seen_ihdr {
            if chunk_type != b"IHDR" || chunk_len != 13 {
                return None;
            }
            seen_ihdr = true;
        } else if chunk_type == b"IEND" {
            if chunk_len != 0 {
                return None;
            }
            return Some(next_pos);
        }

        pos = next_pos;
    }

    None
}
