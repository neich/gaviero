//! gaviero's side: start a helper and attach it to commands.

use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};

use super::filter::{self, Received};
use super::{TraceConfig, TraceStatus};

/// How long a helper may take to start, and to answer.
const START_MS: i32 = 2000;
const ANSWER_MS: i32 = 1000;

/// One helper. Dropping it lets the helper end once the processes it traces
/// are gone.
pub struct WriteTracer {
    sock: Arc<OwnedFd>,
    filter: Arc<Vec<libc::sock_filter>>,
    /// Held while a question is open, so that two callers do not read each
    /// other's answers.
    asking: Mutex<()>,
}

impl WriteTracer {
    /// Start `helper --write-tracer`. Blocks until it is ready.
    pub fn start(helper: &Path, config: &TraceConfig) -> io::Result<Self> {
        let (ours, theirs) = pair()?;
        let mut cmd = std::process::Command::new(helper);
        cmd.arg("--write-tracer")
            .current_dir("/")
            .stdin(theirs)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // A session of its own: neither the terminal nor a group kill that
        // means the agent reaches it.
        // SAFETY: `setsid` is async-signal-safe and touches no memory.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        drop(cmd); // it holds our copy of the helper's end
        std::thread::Builder::new()
            .name("write-tracer-wait".into())
            .spawn(move || child.wait())?;
        Self::connect(ours, config)
    }

    /// [`Self::start`] with the helper on a thread of this process.
    #[cfg(test)]
    pub(crate) fn start_in_thread(config: &TraceConfig) -> io::Result<Self> {
        let (ours, theirs) = pair()?;
        std::thread::spawn(move || super::helper::run(theirs));
        Self::connect(ours, config)
    }

    fn connect(sock: OwnedFd, config: &TraceConfig) -> io::Result<Self> {
        let raw = sock.as_raw_fd();
        filter::send(raw, &serde_json::to_vec(config)?, None)?;
        let mut answer = [0u8; 1];
        let ready = filter::readable(&sock, START_MS)
            && matches!(filter::receive(raw, &mut answer, 0), Received::Message(..))
            && answer == *filter::READY;
        if !ready {
            return Err(io::Error::other("the write tracer did not start"));
        }
        Ok(Self {
            sock: Arc::new(sock),
            filter: Arc::new(filter::filter()),
            asking: Mutex::new(()),
        })
    }

    /// Trace `cmd` and everything it starts.
    pub fn attach(&self, cmd: &mut tokio::process::Command) {
        let (sock, filter) = (self.sock.clone(), self.filter.clone());
        // SAFETY: `install` makes system calls only and does not allocate;
        // what it reads was built before the fork.
        unsafe {
            cmd.pre_exec(move || filter::install(&filter, sock.as_raw_fd()));
        }
    }

    /// Whether the helper still runs.
    pub fn alive(&self) -> bool {
        let gone = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
        filter::poll_one(&self.sock, 0, 0) & gone == 0
    }

    /// Ask the helper how the trace stands; `None` when it does not answer.
    /// Blocks.
    pub fn status(&self) -> Option<TraceStatus> {
        let _one = self.asking.lock().unwrap_or_else(PoisonError::into_inner);
        let sock = self.sock.as_raw_fd();
        let mut buf = vec![0u8; filter::MESSAGE_MAX];
        // An answer that came too late for an earlier question.
        while let Received::Message(..) = filter::receive(sock, &mut buf, libc::MSG_DONTWAIT) {}
        filter::send(sock, &[filter::ASK, 0], None).ok()?;
        if !filter::readable(&self.sock, ANSWER_MS) {
            return None;
        }
        match filter::receive(sock, &mut buf, 0) {
            Received::Message(n, _) => serde_json::from_slice(buf.get(..n)?).ok(),
            Received::Nothing | Received::Closed => None,
        }
    }
}

/// Two connected sockets that keep messages apart.
fn pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    // SAFETY: `fds` has room for the two descriptors.
    if unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both were just created and belong to nobody else.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}
