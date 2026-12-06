use anyhow::{bail, Context, Result};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

/// Where init says which descriptor holds the socket it made for the
/// recovery service.
const SOCKET_ENV: &str = "ANDROID_SOCKET_recovery";

/// Where that socket lies for a program init did not start, such as the
/// one `dpy` is, which asks the pages over it from a shell.
const SOCKET_PATH: &str = "/dev/socket/recovery";

/// How long a program that connected has to send its byte.
const READ_TIMEOUT: Duration = Duration::from_secs(1);

/// The first byte of what `dpy` asks, which a second byte then says the
/// rest of; adbd and fastbootd's one byte never begins with it.
const ASKED: u8 = b'd';

/// What a program asks of the recovery over its socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// adbd, for `adb reboot fastboot`.
    Fastboot,
    /// fastbootd, for `fastboot reboot recovery`.
    Recovery,
    /// `dpy inner` or `dpy cover`: show the inner panel of a fold, or its
    /// cover.
    Panel(bool),
    /// `dpy hz 60`, `dpy hz 120` or `dpy hz auto`: run the panel at that
    /// many frames a second, or at its fastest where none is asked for,
    /// which is 0 here.
    Rate(u32),
}

impl Request {
    fn parse(first: u8, second: u8) -> Result<Request> {
        Ok(match (first, second) {
            (b'f', _) => Request::Fastboot,
            (b'r', _) => Request::Recovery,
            (ASKED, b'i') => Request::Panel(false),
            (ASKED, b'c') => Request::Panel(true),
            (ASKED, b'6') => Request::Rate(60),
            (ASKED, b'2') => Request::Rate(120),
            (ASKED, b'a') => Request::Rate(0),
            (ASKED, _) => bail!("the recovery socket got a display ask of {second:#04x}, which asks for nothing"),
            (first, _) => bail!("the recovery socket got {first:#04x}, which asks for nothing"),
        })
    }

    /// What a program writes to ask for this: one byte where adbd and
    /// fastbootd ask, two where [`ASKED`] begins it.
    fn asked(self) -> Result<Vec<u8>> {
        Ok(match self {
            Request::Fastboot => vec![b'f'],
            Request::Recovery => vec![b'r'],
            Request::Panel(cover) => vec![ASKED, if cover { b'c' } else { b'i' }],
            Request::Rate(0) => vec![ASKED, b'a'],
            Request::Rate(60) => vec![ASKED, b'6'],
            Request::Rate(120) => vec![ASKED, b'2'],
            Request::Rate(hz) => bail!("{hz} Hz is not one the recovery socket asks for; it takes 60, 120 or auto"),
        })
    }

    /// Ask the recovery over the socket init made for it, as adbd and
    /// fastbootd do. Only a program the recovery itself links, `dpy`
    /// among them, calls this.
    pub fn ask(self) -> Result<()> {
        let bytes = self.asked()?;
        let mut stream = UnixStream::connect(SOCKET_PATH).with_context(|| format!("connect to {SOCKET_PATH}"))?;
        stream.write_all(&bytes).with_context(|| format!("ask the recovery over {SOCKET_PATH}"))?;
        Ok(())
    }
}

/// The socket init makes for the recovery service: adbd and fastbootd each
/// connect and write one byte, to have the recovery go over to fastboot or
/// come back from it.
pub struct Control {
    listener: UnixListener,
}

impl Control {
    /// The socket init handed this process, listening; none when the
    /// process was not started by init as the recovery service.
    pub fn open() -> Result<Option<Control>> {
        let Ok(var) = std::env::var(SOCKET_ENV) else { return Ok(None) };
        let fd: RawFd = var.parse().with_context(|| format!("{SOCKET_ENV} is {var:?}"))?;
        // init binds the socket and leaves the listening to the service; the
        // phone's own programs the recovery starts are not to inherit it.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 || unsafe { libc::listen(fd, 4) } < 0 {
            return Err(io::Error::last_os_error()).context("listen on the recovery socket");
        }
        Control::over(unsafe { UnixListener::from_raw_fd(fd) }).map(Some)
    }

    fn over(listener: UnixListener) -> Result<Control> {
        listener.set_nonblocking(true).context("stop the recovery socket from blocking")?;
        Ok(Control { listener })
    }

    /// What to wait on for a program to connect.
    pub fn fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    /// The requests waiting, in the order the programs connected.
    pub fn requests(&self) -> Result<Vec<Request>> {
        let mut out = Vec::new();
        loop {
            let mut stream = match self.listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(out),
                Err(e) => return Err(e).context("accept on the recovery socket"),
            };
            // Some systems hand on the listener's non-blocking mode.
            stream.set_nonblocking(false).context("let the recovery socket's connection block")?;
            let first = take(&mut stream)?;
            // What `dpy` asks for begins with [`ASKED`] and is finished by
            // a second byte; what adbd and fastbootd ask is one byte.
            let second = if first == ASKED { take(&mut stream)? } else { 0 };
            out.push(Request::parse(first, second)?);
        }
    }
}

/// The next byte a program that connected sends, within [`READ_TIMEOUT`].
fn take(stream: &mut UnixStream) -> Result<u8> {
    let mut ready = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    match unsafe { libc::poll(&mut ready, 1, READ_TIMEOUT.as_millis() as i32) } {
        n if n < 0 => return Err(io::Error::last_os_error()).context("wait on the recovery socket's connection"),
        0 => bail!("a program connected to the recovery socket and sent nothing for {} ms", READ_TIMEOUT.as_millis()),
        _ => {}
    }
    let mut byte = [0u8; 1];
    stream.read_exact(&mut byte).context("read what was asked on the recovery socket")?;
    Ok(byte[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;

    fn socket(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("skyward-{name}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn each_program_that_connects_asks_one_thing() {
        let path = socket("asks");
        let control = Control::over(UnixListener::bind(&path).unwrap()).unwrap();
        assert!(control.requests().unwrap().is_empty(), "no one has connected");
        for byte in *b"fr" {
            UnixStream::connect(&path).unwrap().write_all(&[byte]).unwrap();
        }
        assert_eq!(control.requests().unwrap(), vec![Request::Fastboot, Request::Recovery]);
        assert!(control.requests().unwrap().is_empty(), "each is taken once");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_byte_that_asks_for_nothing_is_an_error() {
        let path = socket("nothing");
        let control = Control::over(UnixListener::bind(&path).unwrap()).unwrap();
        UnixStream::connect(&path).unwrap().write_all(b"x").unwrap();
        assert!(control.requests().is_err());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn dpy_asks_for_a_panel_and_a_rate_in_two_bytes() {
        let path = socket("dpy");
        let control = Control::over(UnixListener::bind(&path).unwrap()).unwrap();
        let asks = [
            Request::Panel(false),
            Request::Panel(true),
            Request::Rate(60),
            Request::Rate(120),
            Request::Rate(0),
        ];
        for ask in asks {
            // One program at a time: the listener takes four that have not
            // been read from yet, and this test does not read until it has
            // asked.
            let mut stream = UnixStream::connect(&path).unwrap();
            stream.write_all(&ask.asked().unwrap()).unwrap();
            assert_eq!(control.requests().unwrap(), vec![ask], "what {ask:?} asked for");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_rate_the_socket_cannot_ask_for_is_no_ask() {
        assert!(Request::Rate(90).asked().is_err(), "the socket asks for 60, 120 or auto only");
    }
}
