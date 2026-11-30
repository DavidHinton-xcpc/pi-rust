//! Cancellable output for inherited ACP pipes. A blocked synchronous stdout
//! write can otherwise outlive the server and prevent the plugin from joining.
#![deny(unsafe_code)]

use std::io;
use tokio::io::AsyncWrite;

mod write;
pub use write::{write_frame, WriteTimeouts};

/// A byte stream that can be written from an adapter task.
pub type Output = Box<dyn AsyncWrite + Unpin + Send>;

/// Open stdout for an adapter that exclusively owns the standard streams.
pub fn stdout() -> io::Result<Output> {
    #[cfg(any(unix, windows))]
    if let Some(pipe) = pipe::stdout()? {
        return Ok(Box::new(pipe));
    }
    Ok(Box::new(tokio::io::stdout()))
}

#[cfg(unix)]
mod pipe {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    use std::fs::File;
    use std::io;
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileTypeExt;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::{io::AsyncWrite, net::unix::pipe::Sender};

    pub(super) fn stdout() -> io::Result<Option<Pipe>> {
        let file = File::from(io::stdout().as_fd().try_clone_to_owned()?);
        if !file.metadata()?.file_type().is_fifo() {
            return Ok(None);
        }
        Pipe::new(file).map(Some)
    }

    pub(super) struct Pipe {
        sender: Sender,
        flags: OFlags,
    }

    impl Pipe {
        pub(super) fn new(file: File) -> io::Result<Self> {
            let flags = fcntl_getfl(&file)?;
            // The duplicate shares status flags with stdout. Restore them on
            // failure or when the server releases its exclusive stdio ownership.
            match Sender::from_file(file.try_clone()?) {
                Ok(sender) => Ok(Self { sender, flags }),
                Err(error) => {
                    let _ = fcntl_setfl(&file, flags);
                    Err(error)
                }
            }
        }
    }

    impl Drop for Pipe {
        fn drop(&mut self) {
            let _ = fcntl_setfl(&self.sender, self.flags);
        }
    }

    impl AsyncWrite for Pipe {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.sender).poll_write(cx, bytes)
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod pipe {
    use std::future::Future;
    use std::io;
    use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle};
    use std::pin::Pin;
    use std::ptr::{null, null_mut};
    use std::task::{Context, Poll};
    use tokio::io::AsyncWrite;
    use tokio::time::{Duration, Instant, Sleep};
    use windows_sys::Win32::Storage::FileSystem::{GetFileType, WriteFile, FILE_TYPE_PIPE};
    use windows_sys::Win32::System::Pipes::{
        GetNamedPipeHandleStateW, SetNamedPipeHandleState, PIPE_NOWAIT, PIPE_READMODE_MESSAGE,
    };

    pub(super) fn stdout() -> io::Result<Option<Pipe>> {
        let stdout = io::stdout();
        let handle = stdout.as_handle();
        // SAFETY: the handle is borrowed for the duration of the call.
        if unsafe { GetFileType(handle.as_raw_handle()) } != FILE_TYPE_PIPE {
            return Ok(None);
        }
        Pipe::new(handle.try_clone_to_owned()?).map(Some)
    }

    pub(super) struct Pipe {
        handle: OwnedHandle,
        mode: u32,
        retry: Option<Pin<Box<Sleep>>>,
    }

    impl Pipe {
        pub(super) fn new(handle: OwnedHandle) -> io::Result<Self> {
            let mut mode = 0;
            // A write-only handle may lack read attributes. In that case use
            // the default byte/blocking mode for restoration.
            unsafe {
                GetNamedPipeHandleStateW(
                    handle.as_raw_handle(),
                    &mut mode,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    0,
                )
            };
            let mode = mode & (PIPE_NOWAIT | PIPE_READMODE_MESSAGE);
            // Inherited anonymous pipes cannot use overlapped writes. Immediate
            // writes plus a timer keep the handle cancellable under backpressure.
            set_mode(&handle, mode | PIPE_NOWAIT)?;
            Ok(Self {
                handle,
                mode,
                retry: None,
            })
        }
    }

    fn set_mode(handle: &OwnedHandle, mode: u32) -> io::Result<()> {
        // SAFETY: the owned pipe handle and mode pointer are valid for this call.
        if unsafe { SetNamedPipeHandleState(handle.as_raw_handle(), &mode, null(), null()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    impl Drop for Pipe {
        fn drop(&mut self) {
            let _ = set_mode(&self.handle, self.mode);
        }
    }

    impl AsyncWrite for Pipe {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            if bytes.is_empty() {
                return Poll::Ready(Ok(0));
            }
            if let Some(retry) = &mut self.retry {
                if retry.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
            }
            let mut written = 0;
            // SAFETY: the pipe is in nonblocking mode, and both buffers are
            // valid for this synchronous call. No pointer escapes the call.
            let ok = unsafe {
                WriteFile(
                    self.handle.as_raw_handle(),
                    bytes.as_ptr(),
                    bytes.len().min(u32::MAX as usize) as u32,
                    &mut written,
                    null_mut(),
                )
            };
            if ok == 0 {
                return Poll::Ready(Err(io::Error::last_os_error()));
            }
            if written > 0 {
                self.retry = None;
                return Poll::Ready(Ok(written as usize));
            }
            let deadline = Instant::now() + Duration::from_millis(5);
            let retry = self
                .retry
                .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(deadline)));
            retry.as_mut().reset(deadline);
            // Register the current task for the retry even if the clock ticked
            // between setting the deadline and polling the timer.
            if retry.as_mut().poll(cx).is_ready() {
                cx.waker().wake_by_ref();
            }
            Poll::Pending
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::pipe::Pipe;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn disconnect_cancels_write_to_an_unread_os_pipe() {
        let (reader, writer) = std::io::pipe().unwrap();
        #[cfg(unix)]
        let mut output = {
            use std::os::fd::AsFd;
            Pipe::new(writer.as_fd().try_clone_to_owned().unwrap().into()).unwrap()
        };
        #[cfg(windows)]
        let mut output = {
            use std::os::windows::io::AsHandle;
            Pipe::new(writer.as_handle().try_clone_to_owned().unwrap()).unwrap()
        };
        let (finished, receiver) = std::sync::mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            // Release the read end even if a regression blocks in the OS call.
            let outcome = receiver.recv_timeout(Duration::from_secs(3));
            drop(reader);
            outcome
        });
        let bytes = vec![b'x'; 8 * 1024 * 1024];
        let result =
            tokio::time::timeout(Duration::from_millis(100), output.write_all(&bytes)).await;
        let _ = finished.send(());
        assert!(watchdog.join().unwrap().is_ok());
        assert!(
            result.is_err(),
            "an unread pipe should stay pending: {result:?}"
        );
        #[cfg(unix)]
        {
            use rustix::fs::{fcntl_getfl, OFlags};
            drop(output);
            assert!(!fcntl_getfl(&writer).unwrap().contains(OFlags::NONBLOCK));
        }
    }
}
