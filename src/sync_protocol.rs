use crate::errors::{AdbError, AdbResult};
use crate::progress::{LocalProgressCallback, ProgressCallback, TransferProgress};
use futures_util::future::poll_fn;
use std::io::{ErrorKind, Read, Write};
use std::pin::Pin;
use std::task::Poll;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

pub const ID_STAT: &[u8; 4] = b"STAT";
pub const ID_LIST: &[u8; 4] = b"LIST";
pub const ID_DENT: &[u8; 4] = b"DENT";
pub const ID_RECV: &[u8; 4] = b"RECV";
pub const ID_SEND: &[u8; 4] = b"SEND";
pub const ID_DATA: &[u8; 4] = b"DATA";
pub const ID_DONE: &[u8; 4] = b"DONE";
pub const ID_OKAY: &[u8; 4] = b"OKAY";
pub const ID_FAIL: &[u8; 4] = b"FAIL";

/// Maximum payload bytes per ADB sync `DATA` chunk (64 KiB).
pub const SYNC_DATA_MAX: usize = 65_536;

/// Defensive cap on `FAIL` error message length in ADB sync responses (64 KiB).
const SYNC_FAIL_MAX: usize = 65_536;

/// Short timeout when draining an early `FAIL` frame after a peer-closed write error.
const EARLY_FAIL_READ_TIMEOUT: Duration = Duration::from_millis(500);

/// POSIX file type mask (`S_IFMT`).
pub const S_IFMT: u32 = 0o170_000;

/// POSIX regular file type bit (`S_IFREG`).
pub const S_IFREG: u32 = 0o100_000;

/// Default permission mode used for `sync:SEND` (`S_IFREG | 0o644`).
pub const DEFAULT_PUSH_MODE: u32 = S_IFREG | 0o644;

/// Total byte count usable for pull progress from a sync `STAT` (v1) reply.
///
/// Only regular files qualify: for symlinks `STAT` reports the link itself
/// (its size is the target-path length, not the pulled content), and for
/// directories/devices the size is meaningless, so those return `None`.
/// Note the v1 `STAT` size field is 32-bit, so files of 4 GiB or more
/// report a truncated size.
pub fn regular_file_stat_total(mode: u32, size: u32) -> Option<u64> {
    if mode & S_IFMT == S_IFREG {
        Some(size as u64)
    } else {
        None
    }
}

/// Bound one async transfer I/O step by an opt-in idle timeout.
///
/// `None` (the default everywhere) leaves the step unbounded, preserving
/// the no-idle-timeout contract of long-lived streams; only sync push/pull
/// connections opt in via `transfer_io_timeout`.
pub(crate) async fn with_transfer_io_timeout<T>(
    timeout: Option<Duration>,
    fut: impl std::future::Future<Output = AdbResult<T>>,
) -> AdbResult<T> {
    match timeout {
        None => fut.await,
        Some(duration) => tokio::time::timeout(duration, fut)
            .await
            .map_err(|_| AdbError::timeout(duration.as_secs().max(1)))?,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecvFrame {
    Data(Vec<u8>),
    Done,
    Fail(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecvFrameHeader {
    Payload { id: [u8; 4], payload_len: usize },
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendResponse {
    Okay,
    Fail(String),
}

/// Normalize POSIX permission bits for ADB `sync:SEND` so passing either `0o755`
/// or `0o100755` produces `S_IFREG | (mode & 0o7777)` (`0o100755`).
pub fn normalize_file_mode(mode: u32) -> u32 {
    S_IFREG | (mode & 0o7777)
}

/// Format the `<remote_path>,<decimal_mode>` payload for an ADB sync `SEND` request.
pub fn format_send_path_and_mode(remote_path: &str, mode: u32) -> String {
    format!("{},{}", remote_path, normalize_file_mode(mode))
}

pub fn encode_path_command(command: &[u8; 4], path: &str) -> Vec<u8> {
    let path_bytes = path.as_bytes();
    let mut out = Vec::with_capacity(8 + path_bytes.len());
    out.extend_from_slice(command);
    out.extend_from_slice(&(path_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(path_bytes);
    out
}

/// Encode the initial `SEND` sync request frame (`SEND` + u32 LE len + `"<remote>,<decimal_mode>"`).
pub fn encode_send_request(remote_path: &str, mode: u32) -> AdbResult<Vec<u8>> {
    if remote_path.is_empty() {
        return Err(AdbError::protocol_error(
            "sync SEND remote path must not be empty",
        ));
    }
    let path_and_mode = format_send_path_and_mode(remote_path, mode);
    let len = u32::try_from(path_and_mode.len()).map_err(|_| {
        AdbError::protocol_error("sync SEND path and mode exceeds u32 length limit")
    })?;

    let mut out = Vec::with_capacity(8 + path_and_mode.len());
    out.extend_from_slice(ID_SEND);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(path_and_mode.as_bytes());
    Ok(out)
}

/// Encode an 8-byte `DATA` chunk header (`DATA` + u32 LE chunk_len).
pub fn encode_data_header(chunk_len: usize) -> AdbResult<[u8; 8]> {
    if chunk_len > SYNC_DATA_MAX {
        return Err(AdbError::protocol_error(format!(
            "sync DATA chunk length {} exceeds maximum {}",
            chunk_len, SYNC_DATA_MAX
        )));
    }
    let len = u32::try_from(chunk_len)
        .map_err(|_| AdbError::protocol_error("sync DATA chunk length exceeds u32"))?;
    let mut header = [0_u8; 8];
    header[0..4].copy_from_slice(ID_DATA);
    header[4..8].copy_from_slice(&len.to_le_bytes());
    Ok(header)
}

/// Encode an 8-byte `DONE` trailer (`DONE` + u32 LE mtime).
pub fn encode_done_frame(mtime: u32) -> [u8; 8] {
    let mut frame = [0_u8; 8];
    frame[0..4].copy_from_slice(ID_DONE);
    frame[4..8].copy_from_slice(&mtime.to_le_bytes());
    frame
}

/// Convert a `SystemTime` into a Unix timestamp in seconds (`u32`), saturating cleanly.
pub fn system_time_to_u32(time: SystemTime) -> u32 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| u32::try_from(d.as_secs()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

/// Current Unix timestamp in seconds (`u32`).
pub fn current_unix_timestamp_u32() -> u32 {
    system_time_to_u32(SystemTime::now())
}

pub fn parse_u32_le(data: &[u8]) -> AdbResult<u32> {
    if data.len() != 4 {
        return Err(AdbError::protocol_error("Invalid little-endian u32"));
    }
    Ok(u32::from_le_bytes(data.try_into().map_err(|_| {
        AdbError::protocol_error("Invalid little-endian u32")
    })?))
}

pub fn parse_send_response_header(id: [u8; 4], length: [u8; 4]) -> AdbResult<Option<usize>> {
    match &id {
        ID_OKAY => Ok(None),
        ID_FAIL => Ok(Some(u32::from_le_bytes(length) as usize)),
        _ => Err(AdbError::protocol_error(format!(
            "Unexpected sync SEND response id: {}",
            String::from_utf8_lossy(&id)
        ))),
    }
}

pub fn parse_recv_frame_header(id: [u8; 4], length: [u8; 4]) -> AdbResult<RecvFrameHeader> {
    match &id {
        ID_DATA | ID_FAIL => Ok(RecvFrameHeader::Payload {
            id,
            payload_len: u32::from_le_bytes(length) as usize,
        }),
        ID_DONE => Ok(RecvFrameHeader::Done),
        _ => Err(AdbError::protocol_error(format!(
            "Unexpected sync frame id: {}",
            String::from_utf8_lossy(&id)
        ))),
    }
}

pub fn parse_recv_frame(id: [u8; 4], payload: Vec<u8>) -> AdbResult<RecvFrame> {
    match &id {
        ID_DATA => Ok(RecvFrame::Data(payload)),
        ID_DONE => {
            if payload.is_empty() {
                Ok(RecvFrame::Done)
            } else {
                Err(AdbError::protocol_error("DONE frame must not have payload"))
            }
        }
        ID_FAIL => Ok(RecvFrame::Fail(
            String::from_utf8_lossy(&payload).to_string(),
        )),
        _ => Err(AdbError::protocol_error(format!(
            "Unexpected sync frame id: {}",
            String::from_utf8_lossy(&id)
        ))),
    }
}

pub fn read_recv_frame<R: Read>(reader: &mut R) -> AdbResult<RecvFrame> {
    let mut id = [0_u8; 4];
    reader.read_exact(&mut id)?;

    let mut len = [0_u8; 4];
    reader.read_exact(&mut len)?;
    let header = parse_recv_frame_header(id, len)?;

    let RecvFrameHeader::Payload { id, payload_len } = header else {
        return Ok(RecvFrame::Done);
    };

    let mut payload = vec![0_u8; payload_len];
    if payload_len > 0 {
        reader.read_exact(&mut payload)?;
    }

    parse_recv_frame(id, payload)
}

fn is_peer_closed_write_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
    )
}

async fn finish_send_response_with_prefix<S>(
    stream: &mut S,
    remote_path: &str,
    prefix: &[u8],
) -> AdbResult<()>
where
    S: AsyncRead + Unpin + ?Sized,
{
    let mut header = [0_u8; 8];
    let copy_len = prefix.len().min(header.len());
    header[..copy_len].copy_from_slice(&prefix[..copy_len]);
    if copy_len < header.len() {
        stream.read_exact(&mut header[copy_len..]).await?;
    }

    let resp_id: [u8; 4] = [header[0], header[1], header[2], header[3]];
    let resp_len: [u8; 4] = [header[4], header[5], header[6], header[7]];

    match parse_send_response_header(resp_id, resp_len)? {
        None => Ok(()),
        Some(fail_len) => {
            if fail_len > SYNC_FAIL_MAX {
                return Err(AdbError::protocol_error(format!(
                    "sync SEND '{}' FAIL payload length {} exceeds limit {}",
                    remote_path, fail_len, SYNC_FAIL_MAX
                )));
            }
            let mut msg_buf = vec![0_u8; fail_len];
            let extra_start = prefix.len().saturating_sub(header.len()).min(fail_len);
            if extra_start > 0 {
                msg_buf[..extra_start]
                    .copy_from_slice(&prefix[header.len()..header.len() + extra_start]);
            }
            if extra_start < fail_len {
                stream.read_exact(&mut msg_buf[extra_start..]).await?;
            }
            let reason = String::from_utf8_lossy(&msg_buf).into_owned();
            Err(AdbError::protocol_error(format!(
                "sync SEND '{}' failed: {}",
                remote_path, reason
            )))
        }
    }
}

async fn read_send_response<S>(stream: &mut S, remote_path: &str) -> AdbResult<()>
where
    S: AsyncRead + Unpin + ?Sized,
{
    finish_send_response_with_prefix(stream, remote_path, &[]).await
}

enum WriteOrEarlyRead {
    Written,
    EarlyRead(Vec<u8>),
}

/// Write `data` to `stream` while simultaneously watching the read half for an
/// early sync `FAIL` response from `adbd` (preventing TCP backpressure deadlocks
/// and Windows `RST` races when pushing large payloads to denied paths).
async fn write_all_or_early_read<S>(
    stream: &mut S,
    data: &[u8],
) -> std::io::Result<WriteOrEarlyRead>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    let mut written = 0;
    let mut probe = [0_u8; 64];

    while written < data.len() {
        let step = poll_fn(|cx| {
            let mut rb = ReadBuf::new(&mut probe);
            match Pin::new(&mut *stream).poll_read(cx, &mut rb) {
                Poll::Ready(Ok(())) if !rb.filled().is_empty() => {
                    return Poll::Ready(Ok(WriteOrEarlyRead::EarlyRead(rb.filled().to_vec())));
                }
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(())) | Poll::Pending => {}
            }

            match Pin::new(&mut *stream).poll_write(cx, &data[written..]) {
                Poll::Ready(Ok(0)) => Poll::Ready(Err(std::io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write sync SEND payload",
                ))),
                Poll::Ready(Ok(n)) => {
                    written += n;
                    Poll::Ready(Ok(WriteOrEarlyRead::Written))
                }
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                Poll::Pending => Poll::Pending,
            }
        })
        .await?;

        if let WriteOrEarlyRead::EarlyRead(bytes) = step {
            return Ok(WriteOrEarlyRead::EarlyRead(bytes));
        }
    }

    Ok(WriteOrEarlyRead::Written)
}

async fn resolve_early_send_write_error<S>(
    stream: &mut S,
    remote_path: &str,
    write_err: AdbError,
) -> AdbError
where
    S: AsyncRead + Unpin + ?Sized,
{
    if matches!(&write_err, AdbError::Io(err) if is_peer_closed_write_error(err)) {
        if let Ok(Err(err @ AdbError::ProtocolError { .. })) = tokio::time::timeout(
            EARLY_FAIL_READ_TIMEOUT,
            read_send_response(stream, remote_path),
        )
        .await
        {
            return err;
        }
    }
    write_err
}

fn read_send_response_blocking<S>(stream: &mut S, remote_path: &str) -> AdbResult<()>
where
    S: Read + ?Sized,
{
    let mut resp_id = [0_u8; 4];
    stream.read_exact(&mut resp_id)?;
    let mut resp_len = [0_u8; 4];
    stream.read_exact(&mut resp_len)?;

    match parse_send_response_header(resp_id, resp_len)? {
        None => Ok(()),
        Some(fail_len) => {
            if fail_len > SYNC_FAIL_MAX {
                return Err(AdbError::protocol_error(format!(
                    "sync SEND '{}' FAIL payload length {} exceeds limit {}",
                    remote_path, fail_len, SYNC_FAIL_MAX
                )));
            }
            let mut msg_buf = vec![0_u8; fail_len];
            if fail_len > 0 {
                stream.read_exact(&mut msg_buf)?;
            }
            let reason = String::from_utf8_lossy(&msg_buf).into_owned();
            Err(AdbError::protocol_error(format!(
                "sync SEND '{}' failed: {}",
                remote_path, reason
            )))
        }
    }
}

fn resolve_early_send_write_error_blocking<S>(
    stream: &mut S,
    remote_path: &str,
    write_err: std::io::Error,
) -> AdbError
where
    S: Read + ?Sized,
{
    if is_peer_closed_write_error(&write_err) {
        if let Err(err @ AdbError::ProtocolError { .. }) =
            read_send_response_blocking(stream, remote_path)
        {
            return err;
        }
    }
    AdbError::from(write_err)
}

/// Execute the native ADB sync `SEND` protocol over an already-opened async `sync:` stream.
pub async fn write_send_stream<S, R>(
    stream: &mut S,
    reader: &mut R,
    remote_path: &str,
    mode: u32,
    mtime: u32,
) -> AdbResult<usize>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
    R: AsyncRead + Unpin + ?Sized,
{
    write_send_stream_with_progress(stream, reader, remote_path, mode, mtime, None, None).await
}

/// Like [`write_send_stream`], reporting byte progress after each `DATA`
/// chunk. `total` is the expected byte count when known; the callback
/// returning `false` cancels the transfer with [`AdbError::Cancelled`].
///
/// The initial `transferred == 0` callback runs before the `SEND` frame is
/// written, so cancelling there does not create or truncate the remote
/// file. Cancelling mid-transfer may leave a partial remote file. The
/// final (100%) callback fires after the last `DATA` chunk is written,
/// before the `DONE` frame and the peer's `OKAY` acknowledgement.
pub async fn write_send_stream_with_progress<S, R>(
    stream: &mut S,
    reader: &mut R,
    remote_path: &str,
    mode: u32,
    mtime: u32,
    total: Option<u64>,
    progress: Option<ProgressCallback<'_>>,
) -> AdbResult<usize>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
    R: AsyncRead + Unpin + ?Sized,
{
    write_send_stream_with_progress_timeout(
        stream,
        reader,
        remote_path,
        mode,
        mtime,
        total,
        progress,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_send_stream_with_progress_timeout<S, R>(
    stream: &mut S,
    reader: &mut R,
    remote_path: &str,
    mode: u32,
    mtime: u32,
    total: Option<u64>,
    mut progress: Option<ProgressCallback<'_>>,
    io_timeout: Option<Duration>,
) -> AdbResult<usize>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
    R: AsyncRead + Unpin + ?Sized,
{
    // Initial callback first: cancelling at 0 must not send the SEND frame
    // (which would create/truncate the remote file).
    if let Some(callback) = progress.as_deref_mut() {
        if !callback(TransferProgress::new(0, total)) {
            return Err(AdbError::cancelled(0));
        }
    }

    let send_req = encode_send_request(remote_path, mode)?;
    if let Err(err) = with_transfer_io_timeout(io_timeout, async {
        stream.write_all(&send_req).await.map_err(AdbError::from)
    })
    .await
    {
        return Err(resolve_early_send_write_error(stream, remote_path, err).await);
    }

    let mut buf = vec![0_u8; SYNC_DATA_MAX];
    let mut total_bytes: usize = 0;

    loop {
        let mut filled = 0;
        while filled < SYNC_DATA_MAX {
            let n = with_transfer_io_timeout(io_timeout, async {
                reader
                    .read(&mut buf[filled..])
                    .await
                    .map_err(AdbError::from)
            })
            .await?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }

        let header = encode_data_header(filled)?;
        match with_transfer_io_timeout(io_timeout, async {
            write_all_or_early_read(stream, &header)
                .await
                .map_err(AdbError::from)
        })
        .await
        {
            Ok(WriteOrEarlyRead::Written) => {}
            Ok(WriteOrEarlyRead::EarlyRead(prefix)) => {
                with_transfer_io_timeout(
                    io_timeout,
                    finish_send_response_with_prefix(stream, remote_path, &prefix),
                )
                .await?;
                return Ok(total_bytes);
            }
            Err(err) => {
                return Err(resolve_early_send_write_error(stream, remote_path, err).await);
            }
        }
        match with_transfer_io_timeout(io_timeout, async {
            write_all_or_early_read(stream, &buf[..filled])
                .await
                .map_err(AdbError::from)
        })
        .await
        {
            Ok(WriteOrEarlyRead::Written) => {}
            Ok(WriteOrEarlyRead::EarlyRead(prefix)) => {
                with_transfer_io_timeout(
                    io_timeout,
                    finish_send_response_with_prefix(stream, remote_path, &prefix),
                )
                .await?;
                return Ok(total_bytes);
            }
            Err(err) => {
                return Err(resolve_early_send_write_error(stream, remote_path, err).await);
            }
        }
        total_bytes += filled;
        if let Some(callback) = progress.as_deref_mut() {
            if !callback(TransferProgress::new(total_bytes as u64, total)) {
                return Err(AdbError::cancelled(total_bytes as u64));
            }
        }
    }

    let done = encode_done_frame(mtime);
    match with_transfer_io_timeout(io_timeout, async {
        write_all_or_early_read(stream, &done)
            .await
            .map_err(AdbError::from)
    })
    .await
    {
        Ok(WriteOrEarlyRead::Written) => {}
        Ok(WriteOrEarlyRead::EarlyRead(prefix)) => {
            with_transfer_io_timeout(
                io_timeout,
                finish_send_response_with_prefix(stream, remote_path, &prefix),
            )
            .await?;
            return Ok(total_bytes);
        }
        Err(err) => {
            return Err(resolve_early_send_write_error(stream, remote_path, err).await);
        }
    }
    if let Err(err) = with_transfer_io_timeout(io_timeout, async {
        stream.flush().await.map_err(AdbError::from)
    })
    .await
    {
        return Err(resolve_early_send_write_error(stream, remote_path, err).await);
    }

    with_transfer_io_timeout(io_timeout, read_send_response(stream, remote_path)).await?;
    Ok(total_bytes)
}

/// Execute the native ADB sync `SEND` protocol over an already-opened blocking `sync:` stream.
pub fn write_send_stream_blocking<S, R>(
    stream: &mut S,
    reader: &mut R,
    remote_path: &str,
    mode: u32,
    mtime: u32,
) -> AdbResult<usize>
where
    S: Read + Write + ?Sized,
    R: Read + ?Sized,
{
    write_send_stream_blocking_with_progress(stream, reader, remote_path, mode, mtime, None, None)
}

/// Like [`write_send_stream_blocking`], reporting byte progress after each
/// `DATA` chunk. The callback returning `false` cancels the transfer with
/// [`AdbError::Cancelled`].
///
/// The initial `transferred == 0` callback runs before the `SEND` frame is
/// written, so cancelling there does not create or truncate the remote
/// file. Cancelling mid-transfer may leave a partial remote file. The
/// final (100%) callback fires after the last `DATA` chunk is written,
/// before the `DONE` frame and the peer's `OKAY` acknowledgement.
pub fn write_send_stream_blocking_with_progress<S, R>(
    stream: &mut S,
    reader: &mut R,
    remote_path: &str,
    mode: u32,
    mtime: u32,
    total: Option<u64>,
    mut progress: Option<LocalProgressCallback<'_>>,
) -> AdbResult<usize>
where
    S: Read + Write + ?Sized,
    R: Read + ?Sized,
{
    // Initial callback first: cancelling at 0 must not send the SEND frame
    // (which would create/truncate the remote file).
    if let Some(callback) = progress.as_deref_mut() {
        if !callback(TransferProgress::new(0, total)) {
            return Err(AdbError::cancelled(0));
        }
    }

    let send_req = encode_send_request(remote_path, mode)?;
    if let Err(err) = stream.write_all(&send_req) {
        return Err(resolve_early_send_write_error_blocking(
            stream,
            remote_path,
            err,
        ));
    }

    let mut buf = vec![0_u8; SYNC_DATA_MAX];
    let mut total_bytes: usize = 0;

    loop {
        let mut filled = 0;
        while filled < SYNC_DATA_MAX {
            let n = reader.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }

        let header = encode_data_header(filled)?;
        if let Err(err) = stream.write_all(&header) {
            return Err(resolve_early_send_write_error_blocking(
                stream,
                remote_path,
                err,
            ));
        }
        if let Err(err) = stream.write_all(&buf[..filled]) {
            return Err(resolve_early_send_write_error_blocking(
                stream,
                remote_path,
                err,
            ));
        }
        total_bytes += filled;
        if let Some(callback) = progress.as_deref_mut() {
            if !callback(TransferProgress::new(total_bytes as u64, total)) {
                return Err(AdbError::cancelled(total_bytes as u64));
            }
        }
    }

    let done = encode_done_frame(mtime);
    if let Err(err) = stream.write_all(&done) {
        return Err(resolve_early_send_write_error_blocking(
            stream,
            remote_path,
            err,
        ));
    }
    if let Err(err) = stream.flush() {
        return Err(resolve_early_send_write_error_blocking(
            stream,
            remote_path,
            err,
        ));
    }

    read_send_response_blocking(stream, remote_path)?;
    Ok(total_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_file_mode_sets_regular_file_bit() {
        assert_eq!(normalize_file_mode(0o755), 0o100_755);
        assert_eq!(normalize_file_mode(0o100_755), 0o100_755);
        assert_eq!(normalize_file_mode(0o644), 0o100_644);
        assert_eq!(normalize_file_mode(0o100_644), 0o100_644);
        assert_eq!(
            format_send_path_and_mode("/data/local/tmp/busybox", 0o755),
            "/data/local/tmp/busybox,33261"
        );
        assert_eq!(
            format_send_path_and_mode("/data/local/tmp/file.bin", DEFAULT_PUSH_MODE),
            "/data/local/tmp/file.bin,33188"
        );
    }

    #[test]
    fn encode_send_data_and_done_frames() {
        let send = encode_send_request("/data/local/tmp/busybox", 0o755).unwrap();
        assert_eq!(&send[0..4], b"SEND");
        let expected_spec = b"/data/local/tmp/busybox,33261";
        assert_eq!(
            u32::from_le_bytes(send[4..8].try_into().unwrap()) as usize,
            expected_spec.len()
        );
        assert_eq!(&send[8..], expected_spec);

        let data_hdr = encode_data_header(SYNC_DATA_MAX).unwrap();
        assert_eq!(&data_hdr[0..4], b"DATA");
        assert_eq!(
            u32::from_le_bytes(data_hdr[4..8].try_into().unwrap()) as usize,
            SYNC_DATA_MAX
        );
        assert!(encode_data_header(SYNC_DATA_MAX + 1).is_err());

        let done = encode_done_frame(1_700_000_123);
        assert_eq!(&done[0..4], b"DONE");
        assert_eq!(
            u32::from_le_bytes(done[4..8].try_into().unwrap()),
            1_700_000_123
        );
    }

    struct BrokenPipeFailStream {
        writes_allowed: usize,
        reply: std::io::Cursor<Vec<u8>>,
    }

    impl Read for BrokenPipeFailStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            std::io::Read::read(&mut self.reply, buf)
        }
    }

    impl Write for BrokenPipeFailStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.writes_allowed == 0 {
                return Err(std::io::Error::new(
                    ErrorKind::BrokenPipe,
                    "peer closed after sending FAIL",
                ));
            }
            self.writes_allowed -= 1;
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn blocking_send_recovers_fail_reason_after_broken_pipe() {
        let reason = b"couldn't create file: Read-only file system";
        let mut fail_frame = Vec::new();
        fail_frame.extend_from_slice(ID_FAIL);
        fail_frame.extend_from_slice(&(reason.len() as u32).to_le_bytes());
        fail_frame.extend_from_slice(reason);

        let mut stream = BrokenPipeFailStream {
            writes_allowed: 1, // allow SEND header, fail on first DATA chunk
            reply: std::io::Cursor::new(fail_frame),
        };
        let mut reader = std::io::Cursor::new(vec![0xaa_u8; SYNC_DATA_MAX * 2]);

        let err = write_send_stream_blocking(
            &mut stream,
            &mut reader,
            "/system/__radb_denied_test__",
            0o644,
            1_700_000_000,
        )
        .unwrap_err();
        assert!(matches!(err, AdbError::ProtocolError { .. }));
        assert!(err.to_string().contains("Read-only file system"));
    }

    struct OkayReplyStream {
        written: Vec<u8>,
        reply: std::io::Cursor<Vec<u8>>,
    }

    impl Read for OkayReplyStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            std::io::Read::read(&mut self.reply, buf)
        }
    }

    impl Write for OkayReplyStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn blocking_send_reports_progress_per_chunk() {
        let payload_len = SYNC_DATA_MAX * 2 + 10;
        let mut stream = OkayReplyStream {
            written: Vec::new(),
            reply: std::io::Cursor::new(b"OKAY\0\0\0\0".to_vec()),
        };
        let mut reader = std::io::Cursor::new(vec![0xbb_u8; payload_len]);
        let mut seen: Vec<TransferProgress> = Vec::new();
        let written = write_send_stream_blocking_with_progress(
            &mut stream,
            &mut reader,
            "/data/local/tmp/progress.bin",
            0o644,
            1_700_000_000,
            Some(payload_len as u64),
            Some(&mut |progress| {
                seen.push(progress);
                true
            }),
        )
        .unwrap();
        assert_eq!(written, payload_len);
        let transferred: Vec<u64> = seen.iter().map(|p| p.transferred).collect();
        assert_eq!(
            transferred,
            vec![
                0,
                SYNC_DATA_MAX as u64,
                (SYNC_DATA_MAX * 2) as u64,
                payload_len as u64
            ]
        );
        assert_eq!(seen.last().unwrap().percent(), Some(100.0));
    }

    #[test]
    fn blocking_send_progress_callback_can_cancel() {
        let mut stream = OkayReplyStream {
            written: Vec::new(),
            reply: std::io::Cursor::new(b"OKAY\0\0\0\0".to_vec()),
        };
        let mut reader = std::io::Cursor::new(vec![0xcc_u8; SYNC_DATA_MAX * 3]);
        let err = write_send_stream_blocking_with_progress(
            &mut stream,
            &mut reader,
            "/data/local/tmp/cancel.bin",
            0o644,
            1_700_000_000,
            None,
            Some(&mut |progress| progress.transferred == 0),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            AdbError::Cancelled {
                transferred
            } if transferred == SYNC_DATA_MAX as u64
        ));
    }

    #[test]
    fn blocking_send_cancel_at_zero_writes_no_send_frame() {
        let mut stream = OkayReplyStream {
            written: Vec::new(),
            reply: std::io::Cursor::new(b"OKAY\0\0\0\0".to_vec()),
        };
        let mut reader = std::io::Cursor::new(vec![0xdd_u8; 1024]);
        let err = write_send_stream_blocking_with_progress(
            &mut stream,
            &mut reader,
            "/data/local/tmp/never-created.bin",
            0o644,
            1_700_000_000,
            Some(1024),
            Some(&mut |_progress| false),
        )
        .unwrap_err();
        assert!(matches!(err, AdbError::Cancelled { transferred: 0 }));
        assert!(
            stream.written.is_empty(),
            "cancel at 0 must not write the SEND frame, wrote {:?}",
            &stream.written[..stream.written.len().min(16)]
        );
    }

    #[test]
    fn regular_file_stat_total_only_for_regular_files() {
        assert_eq!(regular_file_stat_total(0o100_644, 1234), Some(1234));
        // Symlink: size is the target-path length, not content length.
        assert_eq!(regular_file_stat_total(0o120_777, 18), None);
        assert_eq!(regular_file_stat_total(0o040_755, 4096), None); // dir
        assert_eq!(regular_file_stat_total(0o020_666, 0), None); // char dev
        assert_eq!(regular_file_stat_total(0, 0), None); // missing
    }

    /// Spawn a fake adbd sync peer on one end of a duplex pipe: drain the
    /// SEND/DATA/DONE frames, record raw bytes, then reply OKAY.
    fn spawn_okay_peer(mut peer: tokio::io::DuplexStream) -> tokio::task::JoinHandle<Vec<u8>> {
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut received = Vec::new();
            let mut buf = [0_u8; 8192];
            loop {
                match peer.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        received.extend_from_slice(&buf[..n]);
                        if received.windows(4).any(|w| w == ID_DONE) {
                            break;
                        }
                    }
                }
            }
            let _ = peer.write_all(b"OKAY\0\0\0\0").await;
            let _ = peer.flush().await;
            received
        })
    }

    #[tokio::test]
    async fn async_send_reports_progress_per_chunk() {
        let payload_len = SYNC_DATA_MAX * 2 + 10;
        let (mut client, peer) = tokio::io::duplex(1 << 20);
        let peer_task = spawn_okay_peer(peer);
        let mut reader = std::io::Cursor::new(vec![0xbb_u8; payload_len]);
        let mut seen: Vec<TransferProgress> = Vec::new();
        let written = write_send_stream_with_progress(
            &mut client,
            &mut reader,
            "/data/local/tmp/progress.bin",
            0o644,
            1_700_000_000,
            Some(payload_len as u64),
            Some(&mut |progress| {
                seen.push(progress);
                true
            }),
        )
        .await
        .unwrap();
        assert_eq!(written, payload_len);
        let transferred: Vec<u64> = seen.iter().map(|p| p.transferred).collect();
        assert_eq!(
            transferred,
            vec![
                0,
                SYNC_DATA_MAX as u64,
                (SYNC_DATA_MAX * 2) as u64,
                payload_len as u64
            ]
        );
        assert_eq!(seen.last().unwrap().percent(), Some(100.0));
        let received = peer_task.await.unwrap();
        assert!(received.starts_with(ID_SEND));
    }

    #[tokio::test]
    async fn async_send_progress_callback_can_cancel() {
        let (mut client, peer) = tokio::io::duplex(1 << 20);
        let peer_task = spawn_okay_peer(peer);
        let mut reader = std::io::Cursor::new(vec![0xcc_u8; SYNC_DATA_MAX * 3]);
        let err = write_send_stream_with_progress(
            &mut client,
            &mut reader,
            "/data/local/tmp/cancel.bin",
            0o644,
            1_700_000_000,
            None,
            Some(&mut |progress| progress.transferred == 0),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            AdbError::Cancelled { transferred }
                if transferred == SYNC_DATA_MAX as u64
        ));
        drop(client);
        let _ = peer_task.await;
    }

    #[tokio::test]
    async fn async_send_cancel_at_zero_writes_no_send_frame() {
        let (mut client, mut peer) = tokio::io::duplex(4096);
        let mut reader = std::io::Cursor::new(vec![0xdd_u8; 1024]);
        let err = write_send_stream_with_progress(
            &mut client,
            &mut reader,
            "/data/local/tmp/never-created.bin",
            0o644,
            1_700_000_000,
            Some(1024),
            Some(&mut |_progress| false),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AdbError::Cancelled { transferred: 0 }));
        // Nothing may have been written to the peer.
        let mut buf = [0_u8; 64];
        let read = tokio::time::timeout(
            Duration::from_millis(100),
            tokio::io::AsyncReadExt::read(&mut peer, &mut buf),
        )
        .await;
        assert!(read.is_err(), "cancel at 0 wrote bytes to the peer");
    }
}
