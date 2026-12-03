/// Host-to-device port forward rule (`adb forward --list`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardItem {
    pub serial: String,
    pub local: String,
    pub remote: String,
}

impl ForwardItem {
    pub fn new<T>(serial: T, local: T, remote: T) -> ForwardItem
    where
        T: ToString,
    {
        ForwardItem {
            serial: serial.to_string(),
            local: local.to_string(),
            remote: remote.to_string(),
        }
    }
}

/// Device-to-host reverse port forward rule (`adb reverse --list`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReverseItem {
    pub serial: String,
    pub remote: String,
    pub local: String,
}

impl ReverseItem {
    pub fn new<T>(serial: T, remote: T, local: T) -> ReverseItem
    where
        T: ToString,
    {
        ReverseItem {
            serial: serial.to_string(),
            remote: remote.to_string(),
            local: local.to_string(),
        }
    }
}
