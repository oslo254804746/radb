use crate::errors::{AdbError, AdbResult};
use crate::protocols::tokio_async::read_header_or_eof;
use async_stream::stream;
use futures_core::Stream;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

#[cfg(feature = "blocking")]
use crate::protocols::blocking::read_header_or_eof as read_header_or_eof_blocking;
#[cfg(feature = "blocking")]
use std::io::{Read, Write};
#[cfg(feature = "blocking")]
use std::net::TcpStream as BlockingTcpStream;

/// ADB `shell,v2` packet ID for writing to remote stdin.
pub const SHELL_V2_ID_STDIN: u8 = 0;
/// ADB `shell,v2` packet ID for bytes from remote stdout.
pub const SHELL_V2_ID_STDOUT: u8 = 1;
/// ADB `shell,v2` packet ID for bytes from remote stderr.
pub const SHELL_V2_ID_STDERR: u8 = 2;
/// ADB `shell,v2` packet ID carrying the 1-byte remote process exit code.
pub const SHELL_V2_ID_EXIT: u8 = 3;
/// ADB `shell,v2` packet ID signaling EOF on remote stdin.
pub const SHELL_V2_ID_CLOSE_STDIN: u8 = 4;
/// ADB `shell,v2` packet ID signaling a PTY window size change.
pub const SHELL_V2_ID_WINDOW_SIZE: u8 = 5;

/// Maximum chunk size for outgoing `shell,v2` stdin packets (64 KiB).
pub const SHELL_V2_MAX_CHUNK_SIZE: usize = 65_536;

/// Defensive maximum incoming `shell,v2` packet payload size (16 MiB).
pub const SHELL_V2_MAX_PACKET_SIZE: usize = 16 * 1024 * 1024;

/// Demultiplexed event received from an ADB `shell,v2` session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellV2Event {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exit(u8),
}

/// Aggregated output of a one-shot ADB `shell,v2` execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellV2Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: Option<u8>,
}

impl ShellV2Output {
    pub fn stdout_string_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_string_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    pub fn success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// Encode a single ADB `shell,v2` packet (`u8 id` + `u32 LE len` + `payload`).
pub fn encode_shell_v2_packet(id: u8, payload: &[u8]) -> AdbResult<Vec<u8>> {
    let len = u32::try_from(payload.len())
        .map_err(|_| AdbError::protocol_error("shell,v2 packet payload exceeds u32 length"))?;
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(id);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Encode a `shell,v2` stdin packet (`id = 0`).
pub fn encode_stdin_packet(data: &[u8]) -> AdbResult<Vec<u8>> {
    encode_shell_v2_packet(SHELL_V2_ID_STDIN, data)
}

/// Encode a `shell,v2` close-stdin packet (`id = 4`, length 0).
pub fn encode_close_stdin_packet() -> [u8; 5] {
    [SHELL_V2_ID_CLOSE_STDIN, 0, 0, 0, 0]
}

/// Encode a `shell,v2` window-size packet (`id = 5`, `"ROWSxCOLS,XPIXELxYPIXEL\0"`).
pub fn encode_window_size_packet(rows: u32, cols: u32, x_pixels: u32, y_pixels: u32) -> Vec<u8> {
    let payload = format!("{rows}x{cols},{x_pixels}x{y_pixels}\0");
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(SHELL_V2_ID_WINDOW_SIZE);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload.as_bytes());
    out
}

/// Parse a 5-byte ADB `shell,v2` packet header into `(id, payload_len)`.
pub fn parse_shell_v2_header(header: [u8; 5]) -> AdbResult<(u8, usize)> {
    let id = header[0];
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > SHELL_V2_MAX_PACKET_SIZE {
        return Err(AdbError::protocol_error(format!(
            "shell,v2 packet length {} exceeds limit {}",
            len, SHELL_V2_MAX_PACKET_SIZE
        )));
    }
    Ok((id, len))
}

/// Parse an incoming `shell,v2` packet into a `ShellV2Event`.
pub fn parse_shell_v2_event(id: u8, payload: Vec<u8>) -> AdbResult<ShellV2Event> {
    match id {
        SHELL_V2_ID_STDOUT => Ok(ShellV2Event::Stdout(payload)),
        SHELL_V2_ID_STDERR => Ok(ShellV2Event::Stderr(payload)),
        SHELL_V2_ID_EXIT => {
            if payload.len() != 1 {
                return Err(AdbError::protocol_error(format!(
                    "shell,v2 exit packet expected 1 byte, got {}",
                    payload.len()
                )));
            }
            Ok(ShellV2Event::Exit(payload[0]))
        }
        other => Err(AdbError::protocol_error(format!(
            "Unexpected incoming shell,v2 packet id: {}",
            other
        ))),
    }
}

/// Read the next `ShellV2Event` from any async reader (`Ok(None)` on clean EOF).
pub async fn read_shell_v2_event<R: AsyncRead + Unpin + ?Sized>(
    reader: &mut R,
) -> AdbResult<Option<ShellV2Event>> {
    let mut header = [0_u8; 5];
    if !read_header_or_eof(reader, &mut header).await? {
        return Ok(None);
    }
    let (id, payload_len) = parse_shell_v2_header(header)?;
    let mut payload = vec![0_u8; payload_len];
    if payload_len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    parse_shell_v2_event(id, payload).map(Some)
}

/// Write stdin bytes as one or more `shell,v2` `STDIN` frames (`id = 0`).
pub async fn write_shell_v2_stdin<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    data: &[u8],
) -> AdbResult<()> {
    if data.is_empty() {
        return Ok(());
    }
    for chunk in data.chunks(SHELL_V2_MAX_CHUNK_SIZE) {
        let packet = encode_stdin_packet(chunk)?;
        writer.write_all(&packet).await?;
    }
    writer.flush().await?;
    Ok(())
}

/// Write a `shell,v2` `CLOSE_STDIN` packet (`id = 4`).
pub async fn write_shell_v2_close_stdin<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
) -> AdbResult<()> {
    let packet = encode_close_stdin_packet();
    writer.write_all(&packet).await?;
    writer.flush().await?;
    Ok(())
}

/// Write a `shell,v2` `WINDOW_SIZE` packet (`id = 5`).
pub async fn write_shell_v2_window_size<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    rows: u32,
    cols: u32,
    x_pixels: u32,
    y_pixels: u32,
) -> AdbResult<()> {
    let packet = encode_window_size_packet(rows, cols, x_pixels, y_pixels);
    writer.write_all(&packet).await?;
    writer.flush().await?;
    Ok(())
}

/// Reader half of a split async `ShellV2Session`.
#[derive(Debug)]
pub struct ShellV2Reader {
    stream: OwnedReadHalf,
}

impl ShellV2Reader {
    /// Read the next `ShellV2Event` without applying any idle read timeout.
    pub async fn next_event(&mut self) -> AdbResult<Option<ShellV2Event>> {
        read_shell_v2_event(&mut self.stream).await
    }

    /// Convert this reader into an async `Stream` of `ShellV2Event` items.
    pub fn into_stream(mut self) -> impl Stream<Item = AdbResult<ShellV2Event>> {
        stream! {
            loop {
                match self.next_event().await {
                    Ok(Some(event)) => yield Ok(event),
                    Ok(None) => break,
                    Err(err) => {
                        yield Err(err);
                        break;
                    }
                }
            }
        }
    }
}

/// Writer half of a split async `ShellV2Session`.
#[derive(Debug)]
pub struct ShellV2Writer {
    stream: OwnedWriteHalf,
}

impl ShellV2Writer {
    /// Send raw bytes to remote stdin (`id = 0`).
    pub async fn write_stdin(&mut self, data: &[u8]) -> AdbResult<()> {
        write_shell_v2_stdin(&mut self.stream, data).await
    }

    /// Signal EOF on remote stdin (`id = 4`).
    pub async fn close_stdin(&mut self) -> AdbResult<()> {
        write_shell_v2_close_stdin(&mut self.stream).await
    }

    /// Notify remote PTY of a window size change (`id = 5`).
    pub async fn resize_window(
        &mut self,
        rows: u32,
        cols: u32,
        x_pixels: u32,
        y_pixels: u32,
    ) -> AdbResult<()> {
        write_shell_v2_window_size(&mut self.stream, rows, cols, x_pixels, y_pixels).await
    }

    /// Shut down the underlying write half of the TCP stream.
    pub async fn shutdown(&mut self) -> AdbResult<()> {
        self.stream.shutdown().await?;
        Ok(())
    }
}

/// Long-lived, timeout-free async ADB `shell,v2,raw:` streaming session.
///
/// Supports full-duplex stdout/stderr/exit-code demultiplexing and stdin writing
/// for long-running remote processes (such as `app_process` daemons and `logcat`),
/// and can be split via [`Self::into_split`] for concurrent read/write tasks.
#[derive(Debug)]
pub struct ShellV2Session {
    reader: ShellV2Reader,
    writer: ShellV2Writer,
}

impl ShellV2Session {
    pub fn new(stream: TcpStream) -> Self {
        let (read_half, write_half) = stream.into_split();
        Self {
            reader: ShellV2Reader { stream: read_half },
            writer: ShellV2Writer { stream: write_half },
        }
    }

    /// Read the next demultiplexed `ShellV2Event` (`Ok(None)` on stream close).
    pub async fn next_event(&mut self) -> AdbResult<Option<ShellV2Event>> {
        self.reader.next_event().await
    }

    /// Write raw bytes to remote stdin (`id = 0`).
    pub async fn write_stdin(&mut self, data: &[u8]) -> AdbResult<()> {
        self.writer.write_stdin(data).await
    }

    /// Close remote stdin (`id = 4`).
    pub async fn close_stdin(&mut self) -> AdbResult<()> {
        self.writer.close_stdin().await
    }

    /// Notify remote shell of a terminal window resize (`id = 5`).
    pub async fn resize_window(
        &mut self,
        rows: u32,
        cols: u32,
        x_pixels: u32,
        y_pixels: u32,
    ) -> AdbResult<()> {
        self.writer
            .resize_window(rows, cols, x_pixels, y_pixels)
            .await
    }

    /// Split into independent reader and writer halves for concurrent tasks.
    pub fn into_split(self) -> (ShellV2Reader, ShellV2Writer) {
        (self.reader, self.writer)
    }

    /// Convert into an async `Stream` of `ShellV2Event` items.
    pub fn into_stream(self) -> impl Stream<Item = AdbResult<ShellV2Event>> {
        let Self { reader, writer } = self;
        stream! {
            let _writer_guard = writer;
            let mut reader = reader;
            loop {
                match reader.next_event().await {
                    Ok(Some(event)) => yield Ok(event),
                    Ok(None) => break,
                    Err(err) => {
                        yield Err(err);
                        break;
                    }
                }
            }
        }
    }

    /// Drain the session to completion, collecting separated stdout, stderr, and exit code.
    pub async fn wait_with_output(mut self) -> AdbResult<ShellV2Output> {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit_code = None;

        while let Some(event) = self.next_event().await? {
            match event {
                ShellV2Event::Stdout(chunk) => stdout.extend_from_slice(&chunk),
                ShellV2Event::Stderr(chunk) => stderr.extend_from_slice(&chunk),
                ShellV2Event::Exit(code) => exit_code = Some(code),
            }
        }

        Ok(ShellV2Output {
            stdout,
            stderr,
            exit_code,
        })
    }
}

/// Synchronous ADB `shell,v2,raw:` streaming session (requires feature `blocking`).
#[cfg(feature = "blocking")]
#[derive(Debug)]
pub struct BlockingShellV2Session {
    stream: BlockingTcpStream,
}

#[cfg(feature = "blocking")]
impl BlockingShellV2Session {
    pub fn new(stream: BlockingTcpStream) -> Self {
        Self { stream }
    }

    pub fn next_event(&mut self) -> AdbResult<Option<ShellV2Event>> {
        let mut header = [0_u8; 5];
        if !read_header_or_eof_blocking(&mut self.stream, &mut header)? {
            return Ok(None);
        }
        let (id, payload_len) = parse_shell_v2_header(header)?;
        let mut payload = vec![0_u8; payload_len];
        if payload_len > 0 {
            self.stream.read_exact(&mut payload)?;
        }
        parse_shell_v2_event(id, payload).map(Some)
    }

    pub fn write_stdin(&mut self, data: &[u8]) -> AdbResult<()> {
        if data.is_empty() {
            return Ok(());
        }
        for chunk in data.chunks(SHELL_V2_MAX_CHUNK_SIZE) {
            let packet = encode_stdin_packet(chunk)?;
            self.stream.write_all(&packet)?;
        }
        self.stream.flush()?;
        Ok(())
    }

    pub fn close_stdin(&mut self) -> AdbResult<()> {
        let packet = encode_close_stdin_packet();
        self.stream.write_all(&packet)?;
        self.stream.flush()?;
        Ok(())
    }

    pub fn resize_window(
        &mut self,
        rows: u32,
        cols: u32,
        x_pixels: u32,
        y_pixels: u32,
    ) -> AdbResult<()> {
        let packet = encode_window_size_packet(rows, cols, x_pixels, y_pixels);
        self.stream.write_all(&packet)?;
        self.stream.flush()?;
        Ok(())
    }

    pub fn wait_with_output(mut self) -> AdbResult<ShellV2Output> {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit_code = None;

        while let Some(event) = self.next_event()? {
            match event {
                ShellV2Event::Stdout(chunk) => stdout.extend_from_slice(&chunk),
                ShellV2Event::Stderr(chunk) => stderr.extend_from_slice(&chunk),
                ShellV2Event::Exit(code) => exit_code = Some(code),
            }
        }

        Ok(ShellV2Output {
            stdout,
            stderr,
            exit_code,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_v2_packet_encode_and_parse() {
        let stdin = encode_stdin_packet(b"hello\n").unwrap();
        assert_eq!(stdin[0], SHELL_V2_ID_STDIN);
        assert_eq!(u32::from_le_bytes(stdin[1..5].try_into().unwrap()), 6);
        assert_eq!(&stdin[5..], b"hello\n");

        assert_eq!(
            encode_close_stdin_packet(),
            [SHELL_V2_ID_CLOSE_STDIN, 0, 0, 0, 0]
        );

        let win = encode_window_size_packet(24, 80, 0, 0);
        assert_eq!(win[0], SHELL_V2_ID_WINDOW_SIZE);
        assert_eq!(&win[5..], b"24x80,0x0\0");

        let (id, len) = parse_shell_v2_header([SHELL_V2_ID_EXIT, 1, 0, 0, 0]).unwrap();
        assert_eq!(id, SHELL_V2_ID_EXIT);
        assert_eq!(len, 1);
        assert_eq!(
            parse_shell_v2_event(SHELL_V2_ID_EXIT, vec![42]).unwrap(),
            ShellV2Event::Exit(42)
        );
        assert!(parse_shell_v2_event(SHELL_V2_ID_EXIT, vec![]).is_err());
    }
}
