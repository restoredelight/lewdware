//! IPC protocols for communication with and between the Lewdware supervisor and engine.
//!
//! The transport is interprocess's *blocking* local sockets (Unix sockets; named pipes on
//! Windows), made async with [`blocking::Unblock`]: each half's I/O runs on the `blocking` thread
//! pool, so the streams can be awaited from any executor (smol, gpui's) without a runtime of
//! their own. Traffic is a few small JSON lines, so a pool thread per open half costs nothing that
//! matters, and one code path on every platform means Linux runs exercise what Windows runs.
//!
//! Two consequences of `Unblock`:
//! - **Writes are buffered.** Nothing reaches the peer until the half is flushed. Use
//!   [`write_line`], which flushes, rather than a bare `write_all`.
//! - **A pool thread can be mid-read when the halves are dropped** (`Unblock` reads ahead), and
//!   that read holds the socket open: the peer would never see EOF. So dropping the last half
//!   shuts the connection down explicitly (see [`Closer`]), which also ends that read.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use anyhow::Result;
use blocking::Unblock;
use futures_lite::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use interprocess::local_socket::{
    self, GenericFilePath, GenericNamespaced, ListenerOptions, Name, ToFsName, ToNsName, prelude::*,
};

pub mod control;
pub mod engine;

/// The receiving half of a connection.
pub struct RecvHalf {
    inner: Unblock<Reader>,
    _closer: Arc<Closer>,
}

/// The sending half of a connection. Buffered: flush after writing (see [`write_line`]).
pub struct SendHalf {
    inner: Unblock<Writer>,
    _closer: Arc<Closer>,
}

impl AsyncRead for RecvHalf {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for SendHalf {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

/// What a connection's pool-thread reader and its [`Closer`] share.
#[derive(Default)]
struct CloseState {
    /// Set by the closer: the reader issues no further reads.
    closed: AtomicBool,
    /// Set once the reader is dropped, i.e. its pool thread let go of the socket.
    reader_done: AtomicBool,
}

/// The receiving half as the pool thread sees it: stops reading once the connection is closed.
struct Reader {
    inner: Arc<local_socket::Stream>,
    state: Arc<CloseState>,
}

impl io::Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.state.closed.load(Ordering::Acquire) {
            return Ok(0);
        }
        (&*self.inner).read(buf)
    }
}

/// The sending side as its pool thread sees it: writes through the shared stream.
struct Writer(Arc<local_socket::Stream>);

impl io::Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.0).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.state.reader_done.store(true, Ordering::Release);
    }
}

/// Shuts a connection down once both halves are dropped, through a duplicate of its socket or
/// pipe handle, so that a pool-thread read still holding the original lets go of it and the peer
/// sees EOF.
struct Closer {
    state: Arc<CloseState>,
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
    #[cfg(windows)]
    handle: std::os::windows::io::OwnedHandle,
}

impl Closer {
    fn new(stream: &local_socket::Stream, state: Arc<CloseState>) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            let local_socket::Stream::UdSocket(socket) = stream;
            Ok(Self {
                state,
                fd: socket.as_fd().try_clone_to_owned()?,
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsHandle;
            let local_socket::Stream::NamedPipe(pipe) = stream;
            Ok(Self {
                state,
                handle: pipe.as_handle().try_clone_to_owned()?,
            })
        }
    }
}

impl Drop for Closer {
    fn drop(&mut self) {
        self.state.closed.store(true, Ordering::Release);

        // Shutdown is sticky: a read in progress returns, and any later one returns at once.
        #[cfg(unix)]
        {
            let socket = std::os::unix::net::UnixStream::from(
                self.fd
                    .try_clone()
                    .expect("could not duplicate a socket fd"),
            );
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }

        // Cancelling only reaches a read already issued, and the reader might be just about to
        // issue one (it checks `closed` first, but not atomically with the read), so keep
        // cancelling until it has let go, for at most a few seconds.
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::{Foundation::HANDLE, System::IO::CancelIoEx};

            let state = self.state.clone();
            let handle = self.handle.try_clone();
            let cancel = move || {
                let Ok(handle) = handle else { return };
                for _ in 0..500 {
                    if state.reader_done.load(Ordering::Acquire) {
                        return;
                    }
                    unsafe {
                        let _ = CancelIoEx(HANDLE(handle.as_raw_handle()), None);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            };
            let _ = std::thread::Builder::new()
                .name("ipc-close".into())
                .spawn(cancel);
        }
    }
}

/// A connection, already split so its halves can be used from separate tasks. Both halves share
/// one interprocess stream: `&Stream` supports concurrent receive and send on every platform.
pub struct Stream {
    pub recv: RecvHalf,
    pub send: SendHalf,
}

impl Stream {
    pub async fn connect(name: Name<'static>) -> io::Result<Self> {
        let stream = blocking::unblock(move || local_socket::Stream::connect(name)).await?;
        Self::from_sync(stream)
    }

    fn from_sync(stream: local_socket::Stream) -> io::Result<Self> {
        let state = Arc::new(CloseState::default());
        let closer = Arc::new(Closer::new(&stream, state.clone())?);
        let stream = Arc::new(stream);
        Ok(Self {
            recv: RecvHalf {
                inner: Unblock::new(Reader {
                    inner: stream.clone(),
                    state,
                }),
                _closer: closer.clone(),
            },
            send: SendHalf {
                inner: Unblock::new(Writer(stream)),
                _closer: closer,
            },
        })
    }

    pub fn split(self) -> (RecvHalf, SendHalf) {
        (self.recv, self.send)
    }
}

/// A listening socket. Accepting runs on a dedicated thread, which hands each connection over a
/// channel; it ends at the first accept after the `Listener` is dropped.
pub struct Listener {
    incoming: async_channel::Receiver<io::Result<Stream>>,
}

impl Listener {
    pub async fn accept(&self) -> io::Result<Stream> {
        self.incoming
            .recv()
            .await
            .map_err(|_| io::Error::other("the accept thread stopped"))?
    }
}

fn socket_name(id: &str) -> Result<Name<'static>> {
    if GenericNamespaced::is_supported() {
        Ok(format!("lewdware-{id}.sock").to_ns_name::<GenericNamespaced>()?)
    } else {
        let dir = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
        Ok(dir
            .join(format!("lewdware-{id}.sock"))
            .to_fs_name::<GenericFilePath>()?)
    }
}

pub fn bind_listener(name: Name<'static>) -> Result<Listener> {
    let listener = ListenerOptions::new()
        .name(name)
        .try_overwrite(true)
        .create_sync()?;
    let (tx, incoming) = async_channel::unbounded();
    std::thread::Builder::new()
        .name("ipc-accept".into())
        .spawn(move || {
            loop {
                let conn = listener.accept().and_then(Stream::from_sync);
                if tx.send_blocking(conn).is_err() {
                    return;
                }
            }
        })?;
    Ok(Listener { incoming })
}

/// Reads one line, failing if the peer closed first. Prefer holding one `BufReader` over a half
/// for a stream of lines: a `BufReader` may read past the line it returns.
pub async fn read_line(recv: &mut RecvHalf) -> Result<String> {
    let mut reader = BufReader::new(recv);
    let mut line = String::new();
    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        anyhow::bail!("connection closed");
    }
    anyhow::ensure!(
        reader.buffer().is_empty(),
        "the peer sent more than one line where one was expected"
    );
    Ok(line)
}

/// Writes `line` and a newline, and flushes so it actually reaches the peer.
pub async fn write_line(send: &mut SendHalf, line: &str) -> Result<()> {
    let mut buf = Vec::with_capacity(line.len() + 1);
    buf.extend_from_slice(line.as_bytes());
    buf.push(b'\n');
    send.write_all(&buf).await?;
    send.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_cross_a_connection_in_both_directions() {
        let name = socket_name(&format!("test-{}", uuid::Uuid::new_v4())).unwrap();
        let listener = bind_listener(name.clone()).unwrap();
        futures_lite::future::block_on(async {
            let server = async {
                let mut conn = listener.accept().await.unwrap();
                let line = read_line(&mut conn.recv).await.unwrap();
                write_line(&mut conn.send, &format!("echo {}", line.trim_end()))
                    .await
                    .unwrap();
                // Wait for the client to hang up: this read only returns at EOF.
                let mut reader = BufReader::new(conn.recv);
                let mut rest = String::new();
                assert_eq!(reader.read_line(&mut rest).await.unwrap(), 0);
            };
            let client = async {
                let mut conn = Stream::connect(name).await.unwrap();
                write_line(&mut conn.send, "hello").await.unwrap();
                let reply = read_line(&mut conn.recv).await.unwrap();
                assert_eq!(reply, "echo hello\n");
                // `conn` drops here with its pool thread blocked reading ahead: the server must
                // still see EOF.
            };
            futures_lite::future::zip(server, client).await;
        });
    }
}
