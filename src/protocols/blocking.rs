use crate::errors::{AdbError, AdbResult};
use crate::protocols::frame;
use log::trace;
use std::io::{Read, Write};

/// Read an exact header into `buf`, returning `Ok(false)` on a clean EOF at
/// byte 0 and `Err(UnexpectedEof)` if EOF occurs mid-header.
pub(crate) fn read_header_or_eof<R: Read + ?Sized>(
    reader: &mut R,
    buf: &mut [u8],
) -> AdbResult<bool> {
    let mut read_total = 0;
    while read_total < buf.len() {
        let n = reader.read(&mut buf[read_total..])?;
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

pub trait AdbProtocol: Read + Write {
    fn send_command(&mut self, command: &str) -> AdbResult<()> {
        let packet = frame::try_build_command_packet(command)?;
        self.send_all(&packet)
    }

    fn send(&mut self, data: &[u8]) -> AdbResult<usize> {
        self.send_all(data)?;
        Ok(data.len())
    }

    fn send_all(&mut self, data: &[u8]) -> AdbResult<()> {
        trace!("adb send {} bytes", data.len());
        self.write_all(data)?;
        self.flush()?;
        Ok(())
    }

    fn recv(&mut self, n: usize) -> AdbResult<Vec<u8>> {
        self.recv_exact(n)
    }

    fn recv_exact(&mut self, n: usize) -> AdbResult<Vec<u8>> {
        trace!("adb recv_exact {} bytes", n);
        if n == 0 {
            return Ok(Vec::new());
        }
        let mut target = vec![0; n];
        self.read_exact(&mut target)?;
        Ok(target)
    }

    fn read_string(&mut self, size: usize) -> AdbResult<String> {
        let data = self.recv_exact(size)?;
        Ok(String::from_utf8_lossy(&data).to_string())
    }

    fn read_response(&mut self) -> AdbResult<String> {
        let length_buf = self.recv_exact(4)?;
        let length = frame::parse_length_prefix(&length_buf)?;
        let data_buf = self.recv_exact(length)?;
        Ok(String::from_utf8_lossy(&data_buf).to_string())
    }

    fn read_bytes_until_close(&mut self) -> AdbResult<Vec<u8>> {
        let mut content = Vec::new();
        self.read_to_end(&mut content)?;
        Ok(content)
    }

    fn read_until_close(&mut self) -> AdbResult<String> {
        let content = self.read_bytes_until_close()?;
        Ok(String::from_utf8_lossy(&content).to_string())
    }

    fn check_okay(&mut self, command: &str) -> AdbResult<()> {
        let response = self.recv_exact(4)?;

        if frame::is_okay_response(&response) {
            Ok(())
        } else if frame::is_fail_response(&response) {
            let error_msg = self.read_response()?;
            Err(AdbError::command_failed(command, error_msg))
        } else {
            Err(AdbError::protocol_error(format!(
                "Unexpected response to '{}': {}",
                command,
                String::from_utf8_lossy(&response)
            )))
        }
    }

    fn check_optional_second_okay(&mut self, command: &str) -> AdbResult<()> {
        let mut response = [0_u8; 4];
        if !read_header_or_eof(self, &mut response)? {
            return Ok(());
        }
        if frame::is_okay_response(&response) {
            Ok(())
        } else if frame::is_fail_response(&response) {
            let error_msg = self.read_response()?;
            Err(AdbError::command_failed(command, error_msg))
        } else {
            Err(AdbError::protocol_error(format!(
                "Unexpected response to '{}': {}",
                command,
                String::from_utf8_lossy(&response)
            )))
        }
    }

    fn read_reverse_response(&mut self, command: &str) -> AdbResult<String> {
        let prefix = self.recv_exact(4)?;
        if frame::is_okay_response(&prefix) {
            self.read_response()
        } else if frame::is_fail_response(&prefix) {
            let error_msg = self.read_response()?;
            Err(AdbError::command_failed(command, error_msg))
        } else {
            let length = frame::parse_length_prefix(&prefix)?;
            let data_buf = self.recv_exact(length)?;
            Ok(String::from_utf8_lossy(&data_buf).to_string())
        }
    }

    fn send_cmd_then_check_okay(&mut self, command: &str) -> AdbResult<()> {
        self.send_command(command)?;
        self.check_okay(command)
    }
}

impl<T: Read + Write> AdbProtocol for T {}
