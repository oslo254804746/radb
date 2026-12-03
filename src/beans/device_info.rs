use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::str::FromStr;

/// Connection state of an ADB device as reported by `host:devices` / `host:devices-l`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DeviceState {
    Device,
    Offline,
    Unauthorized,
    Bootloader,
    Recovery,
    Unknown(String),
}

impl DeviceState {
    /// Parse a device state string from ADB server output.
    pub fn parse(state: &str) -> Self {
        let trimmed = state.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "device" => DeviceState::Device,
            "offline" => DeviceState::Offline,
            "unauthorized" => DeviceState::Unauthorized,
            "bootloader" => DeviceState::Bootloader,
            "recovery" => DeviceState::Recovery,
            _ => DeviceState::Unknown(trimmed.to_string()),
        }
    }

    /// Return the wire representation of the device state.
    pub fn as_str(&self) -> &str {
        match self {
            DeviceState::Device => "device",
            DeviceState::Offline => "offline",
            DeviceState::Unauthorized => "unauthorized",
            DeviceState::Bootloader => "bootloader",
            DeviceState::Recovery => "recovery",
            DeviceState::Unknown(other) => other.as_str(),
        }
    }

    /// Returns `true` when the device is online and ready to accept ADB commands.
    pub fn is_online(&self) -> bool {
        matches!(self, DeviceState::Device)
    }
}

impl fmt::Display for DeviceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DeviceState {
    type Err = Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::parse(s))
    }
}

impl From<&str> for DeviceState {
    fn from(s: &str) -> Self {
        Self::parse(s)
    }
}

impl From<String> for DeviceState {
    fn from(s: String) -> Self {
        Self::parse(&s)
    }
}

/// Short device entry returned by `host:devices` and `host:track-devices`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceShort {
    pub serial: String,
    pub state: DeviceState,
}

impl DeviceShort {
    pub fn new<S: Into<String>>(serial: S, state: DeviceState) -> Self {
        Self {
            serial: serial.into(),
            state,
        }
    }
}

/// Detailed device entry returned by `host:devices-l` and `host:track-devices-l`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceLong {
    pub serial: String,
    pub state: DeviceState,
    pub usb: Option<String>,
    pub product: Option<String>,
    pub model: Option<String>,
    pub device: Option<String>,
    pub transport_id: Option<u64>,
}

impl DeviceLong {
    pub fn to_short(&self) -> DeviceShort {
        DeviceShort {
            serial: self.serial.clone(),
            state: self.state.clone(),
        }
    }
}

/// Legacy device info struct retained for compatibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbDeviceInfo {
    pub serial: String,
    pub state: String,
    pub properties: HashMap<String, String>,
}

impl AdbDeviceInfo {
    pub fn new(serial: String, state: String) -> AdbDeviceInfo {
        AdbDeviceInfo {
            serial,
            state,
            properties: HashMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_state_parses_known_and_unknown_variants() {
        assert_eq!(DeviceState::parse("device"), DeviceState::Device);
        assert!(DeviceState::Device.is_online());
        assert_eq!(DeviceState::parse("offline"), DeviceState::Offline);
        assert_eq!(
            DeviceState::parse("unauthorized"),
            DeviceState::Unauthorized
        );
        assert_eq!(DeviceState::parse("bootloader"), DeviceState::Bootloader);
        assert_eq!(DeviceState::parse("recovery"), DeviceState::Recovery);
        assert_eq!(
            DeviceState::parse("sideload"),
            DeviceState::Unknown("sideload".to_string())
        );
        assert_eq!(DeviceState::Unknown("sideload".into()).as_str(), "sideload");
    }
}
