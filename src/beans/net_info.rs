use crate::errors::{AdbError, AdbResult};
use std::fmt::Display;

/// 网络连接类型枚举
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkType {
    Tcp,
    Unix,
    Dev,
    Local,
    LocalReserved,
    LocalFileSystem,
    LocalAbstract,
}

impl Display for NetworkType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let str = match self {
            NetworkType::Tcp => "tcp:",
            NetworkType::Unix | NetworkType::LocalAbstract => "localabstract:",
            NetworkType::Dev => "dev:",
            NetworkType::Local => "local:",
            NetworkType::LocalReserved => "localreserved:",
            NetworkType::LocalFileSystem => "localfilesystem:",
        };
        write!(f, "{}", str)
    }
}

impl NetworkType {
    /// 从字符串解析网络类型
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        s.parse().ok()
    }
}

impl std::str::FromStr for NetworkType {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "tcp" => Ok(NetworkType::Tcp),
            "unix" | "localabstract" => Ok(NetworkType::LocalAbstract),
            "dev" => Ok(NetworkType::Dev),
            "local" => Ok(NetworkType::Local),
            "localreserved" => Ok(NetworkType::LocalReserved),
            "localfilesystem" => Ok(NetworkType::LocalFileSystem),
            _ => Err(()),
        }
    }
}

/// Strongly typed ADB device socket endpoint for `AdbDevice::create_connection`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NetworkEndpoint {
    /// Device TCP port (`tcp:<port>`).
    Tcp(u16),
    /// Linux abstract Unix domain socket (`localabstract:<name>`, e.g. `Unity-<pkg>`).
    LocalAbstract(String),
    /// Filesystem Unix domain socket (`localfilesystem:<path>`).
    LocalFilesystem(String),
    /// Reserved Unix domain socket (`localreserved:<name>`).
    LocalReserved(String),
    /// Local socket (`local:<name>`).
    Local(String),
    /// Character device (`dev:<path>`).
    Dev(String),
}

impl NetworkEndpoint {
    pub fn tcp(port: u16) -> Self {
        Self::Tcp(port)
    }

    pub fn local_abstract<S: Into<String>>(name: S) -> Self {
        Self::LocalAbstract(name.into())
    }

    pub fn local_filesystem<S: Into<String>>(path: S) -> Self {
        Self::LocalFilesystem(path.into())
    }

    pub fn local_reserved<S: Into<String>>(name: S) -> Self {
        Self::LocalReserved(name.into())
    }

    pub fn local<S: Into<String>>(name: S) -> Self {
        Self::Local(name.into())
    }

    pub fn dev<S: Into<String>>(path: S) -> Self {
        Self::Dev(path.into())
    }

    /// Convert a legacy `(NetworkType, address)` pair into a typed `NetworkEndpoint`.
    pub fn from_network_type<S: Display>(network_type: NetworkType, address: S) -> AdbResult<Self> {
        let addr = address.to_string();
        match network_type {
            NetworkType::Tcp => {
                let port = addr.parse::<u16>().map_err(|_| {
                    AdbError::parse_error(format!("Invalid TCP port for create_connection: {addr}"))
                })?;
                Ok(Self::Tcp(port))
            }
            NetworkType::Unix | NetworkType::LocalAbstract => Ok(Self::LocalAbstract(addr)),
            NetworkType::LocalFileSystem => Ok(Self::LocalFilesystem(addr)),
            NetworkType::LocalReserved => Ok(Self::LocalReserved(addr)),
            NetworkType::Local => Ok(Self::Local(addr)),
            NetworkType::Dev => Ok(Self::Dev(addr)),
        }
    }

    /// Format the ADB service command string (e.g. `tcp:8888`, `localabstract:Unity-com.foo`).
    pub fn to_adb_service(&self) -> AdbResult<String> {
        match self {
            NetworkEndpoint::Tcp(port) => Ok(format!("tcp:{port}")),
            NetworkEndpoint::LocalAbstract(name) => {
                if name.is_empty() {
                    return Err(AdbError::protocol_error(
                        "localabstract socket name must not be empty",
                    ));
                }
                Ok(format!("localabstract:{name}"))
            }
            NetworkEndpoint::LocalFilesystem(path) => {
                if path.is_empty() {
                    return Err(AdbError::protocol_error(
                        "localfilesystem socket path must not be empty",
                    ));
                }
                Ok(format!("localfilesystem:{path}"))
            }
            NetworkEndpoint::LocalReserved(name) => {
                if name.is_empty() {
                    return Err(AdbError::protocol_error(
                        "localreserved socket name must not be empty",
                    ));
                }
                Ok(format!("localreserved:{name}"))
            }
            NetworkEndpoint::Local(name) => {
                if name.is_empty() {
                    return Err(AdbError::protocol_error(
                        "local socket name must not be empty",
                    ));
                }
                Ok(format!("local:{name}"))
            }
            NetworkEndpoint::Dev(path) => {
                if path.is_empty() {
                    return Err(AdbError::protocol_error(
                        "dev endpoint path must not be empty",
                    ));
                }
                Ok(format!("dev:{path}"))
            }
        }
    }
}

impl Display for NetworkEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetworkEndpoint::Tcp(port) => write!(f, "tcp:{port}"),
            NetworkEndpoint::LocalAbstract(name) => write!(f, "localabstract:{name}"),
            NetworkEndpoint::LocalFilesystem(path) => write!(f, "localfilesystem:{path}"),
            NetworkEndpoint::LocalReserved(name) => write!(f, "localreserved:{name}"),
            NetworkEndpoint::Local(name) => write!(f, "local:{name}"),
            NetworkEndpoint::Dev(path) => write!(f, "dev:{path}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_network_type_display() {
        assert_eq!(NetworkType::Tcp.to_string(), "tcp:");
        assert_eq!(NetworkType::LocalAbstract.to_string(), "localabstract:");
        assert_eq!(NetworkType::Dev.to_string(), "dev:");
    }

    #[test]
    fn test_network_type_from_str() {
        assert_eq!(NetworkType::from_str("tcp"), Some(NetworkType::Tcp));
        assert_eq!(
            NetworkType::from_str("localabstract"),
            Some(NetworkType::LocalAbstract)
        );
        assert_eq!(NetworkType::from_str("invalid"), None);
    }

    #[test]
    fn test_network_endpoint_service_formatting() {
        assert_eq!(
            NetworkEndpoint::Tcp(8888).to_adb_service().unwrap(),
            "tcp:8888"
        );
        assert_eq!(
            NetworkEndpoint::LocalAbstract("Unity-com.example.game".into())
                .to_adb_service()
                .unwrap(),
            "localabstract:Unity-com.example.game"
        );
        assert_eq!(
            NetworkEndpoint::LocalFilesystem("/data/local/tmp/radb_agent.sock".into())
                .to_adb_service()
                .unwrap(),
            "localfilesystem:/data/local/tmp/radb_agent.sock"
        );
        assert!(NetworkEndpoint::LocalAbstract(String::new())
            .to_adb_service()
            .is_err());
        assert!(NetworkEndpoint::LocalFilesystem(String::new())
            .to_adb_service()
            .is_err());
    }
}
