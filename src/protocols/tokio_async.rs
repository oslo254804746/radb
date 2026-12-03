use crate::errors::{AdbError, AdbResult};
use crate::protocols::frame;
use async_trait::async_trait;
use log::trace;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Read an exact header into `buf`, returning `Ok(false)` on a clean EOF at
/// byte 0 and `Err(UnexpectedEof)` if EOF occurs mid-header.
pub(crate) async fn read_header_or_eof<R: AsyncRead + Unpin + ?Sized>(
    reader: &mut R,
    buf: &mut [u8],
) -> AdbResult<bool> {
    let mut read_total = 0;
    while read_total < buf.len() {
        let n = reader.read(&mut buf[read_total..]).await?;
        if n == 0 {
            if read_total == 0 {
                return Ok(false);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!(
                    "unexpected EOF after reading {} of {} header bytes",
                    read_total,
                    buf.len()
                ),
            )
            .into());
        }
        read_total += n;
    }
    Ok(true)
}

#[async_trait]
pub trait AdbProtocol: AsyncRead + AsyncWrite + Unpin + Send {
    async fn send_command(&mut self, command: &str) -> AdbResult<()> {
        let packet = frame::try_build_command_packet(command)?;
        self.send_all(&packet).await
    }

    async fn send(&mut self, data: &[u8]) -> AdbResult<usize> {
        self.send_all(data).await?;
        Ok(data.len())
    }

    async fn send_all(&mut self, data: &[u8]) -> AdbResult<()> {
        trace!("adb send {} bytes", data.len());
        self.write_all(data).await?;
        self.flush().await?;
        Ok(())
    }

    async fn recv(&mut self, n: usize) -> AdbResult<Vec<u8>> {
        self.recv_exact(n).await
    }

    async fn recv_exact(&mut self, n: usize) -> AdbResult<Vec<u8>> {
        trace!("adb recv_exact {} bytes", n);
        if n == 0 {
            return Ok(Vec::new());
        }
        let mut target = vec![0; n];
        self.read_exact(&mut target).await?;
        Ok(target)
    }

    async fn read_string(&mut self, size: usize) -> AdbResult<String> {
        let data = self.recv_exact(size).await?;
        Ok(String::from_utf8_lossy(&data).to_string())
    }

    async fn read_response(&mut self) -> AdbResult<String> {
        let length_buf = self.recv_exact(4).await?;
        let length = frame::parse_length_prefix(&length_buf)?;
        let data_buf = self.recv_exact(length).await?;
        Ok(String::from_utf8_lossy(&data_buf).to_string())
    }

    /// Read a length-prefixed ADB frame, returning `Ok(None)` on clean EOF at the
    /// 4-byte length boundary (used for `host:track-devices` / `host:track-devices-l`).
    async fn read_response_opt(&mut self) -> AdbResult<Option<String>> {
        let mut length_buf = [0_u8; 4];
        if !read_header_or_eof(self, &mut length_buf).await? {
            return Ok(None);
        }
        let length = frame::parse_length_prefix(&length_buf)?;
        let data_buf = self.recv_exact(length).await?;
        Ok(Some(String::from_utf8_lossy(&data_buf).to_string()))
    }

    async fn check_okay(&mut self, command: &str) -> AdbResult<()> {
        let response = self.recv_exact(4).await?;

        if frame::is_okay_response(&response) {
            Ok(())
        } else if frame::is_fail_response(&response) {
            let error_msg = self.read_response().await?;
            Err(AdbError::command_failed(command, error_msg))
        } else {
            Err(AdbError::protocol_error(format!(
                "Unexpected response to '{}': {}",
                command,
                String::from_utf8_lossy(&response)
            )))
        }
    }

    /// Check an optional second status frame (real `adbd` sends a second `OKAY`/`FAIL`
    /// for `reverse:forward`, `reverse:killforward`, `reverse:killforward-all`, while
    /// single-OKAY endpoints close immediately after the first `OKAY`).
    async fn check_optional_second_okay(&mut self, command: &str) -> AdbResult<()> {
        let mut response = [0_u8; 4];
        if !read_header_or_eof(self, &mut response).await? {
            return Ok(());
        }
        if frame::is_okay_response(&response) {
            Ok(())
        } else if frame::is_fail_response(&response) {
            let error_msg = self.read_response().await?;
            Err(AdbError::command_failed(command, error_msg))
        } else {
            Err(AdbError::protocol_error(format!(
                "Unexpected response to '{}': {}",
                command,
                String::from_utf8_lossy(&response)
            )))
        }
    }

    /// Read the response payload of `reverse:list-forward`, handling both real `adbd`
    /// (`OKAY` + 4-hex-len + payload / `FAIL` + error) and single-`OKAY` servers
    /// (4-hex-len + payload directly).
    async fn read_reverse_response(&mut self, command: &str) -> AdbResult<String> {
        let prefix = self.recv_exact(4).await?;
        if frame::is_okay_response(&prefix) {
            self.read_response().await
        } else if frame::is_fail_response(&prefix) {
            let error_msg = self.read_response().await?;
            Err(AdbError::command_failed(command, error_msg))
        } else {
            let length = frame::parse_length_prefix(&prefix)?;
            let data_buf = self.recv_exact(length).await?;
            Ok(String::from_utf8_lossy(&data_buf).to_string())
        }
    }

    async fn send_cmd_then_check_okay(&mut self, command: &str) -> AdbResult<()> {
        self.send_command(command).await?;
        self.check_okay(command).await
    }

    async fn read_bytes_until_close(&mut self) -> AdbResult<Vec<u8>> {
        let mut content = Vec::new();
        self.read_to_end(&mut content).await?;
        Ok(content)
    }

    async fn read_until_close(&mut self) -> AdbResult<String> {
        let content = self.read_bytes_until_close().await?;
        Ok(String::from_utf8_lossy(&content).to_string())
    }
}

#[async_trait]
impl<T> AdbProtocol for T where T: AsyncRead + AsyncWrite + Unpin + Send {}
