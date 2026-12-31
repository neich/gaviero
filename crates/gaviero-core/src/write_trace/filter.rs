//! The seccomp filter, and the messages that carry its listener to the helper.

use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::time::Instant;

// Kernel constants that libc 0.2.183 does not have (checked with a C program).
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
pub(super) const NOTIF_RECV: libc::c_ulong = 0xc050_2100;
pub(super) const NOTIF_SEND: libc::c_ulong = 0xc018_2101;
pub(super) const NOTIF_ID_VALID: libc::c_ulong = 0x4008_2102;

/// Flags of an open call that can change the file or create it.
pub(super) const WRITE_FLAGS: u32 =
    (libc::O_WRONLY | libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC) as u32;

/// First byte of a message: a command's filter works and its listener is
/// attached; the filter could not be installed (the second byte is the
/// `errno`); the host asks for the status.
pub(super) const ATTACHED: u8 = b'L';
pub(super) const FAILED: u8 = b'E';
pub(super) const ASK: u8 = b'?';
/// The helper's whole first message.
pub(super) const READY: &[u8] = b"R";

/// Larger than any message.
pub(super) const MESSAGE_MAX: usize = 256 * 1024;

/// Report every call that writes, renames or removes a file, refuse
/// `io_uring`, and allow the rest.
pub(super) fn filter() -> Vec<libc::sock_filter> {
    use libc::{BPF_ABS, BPF_JEQ, BPF_JMP, BPF_JSET, BPF_K, BPF_LD, BPF_RET, BPF_W};
    let op = |code: u32, k: u32, jt: u8, jf: u8| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let load = |offset: usize| op(BPF_LD | BPF_W | BPF_ABS, offset as u32, 0, 0);
    let ret = |action: u32| op(BPF_RET | BPF_K, action, 0, 0);
    let equal = |k: u32, yes: u8, no: u8| op(BPF_JMP | BPF_JEQ | BPF_K, k, yes, no);
    let any_bit = |k: u32, yes: u8, no: u8| op(BPF_JMP | BPF_JSET | BPF_K, k, yes, no);
    let nr = std::mem::offset_of!(libc::seccomp_data, nr);
    let arch = std::mem::offset_of!(libc::seccomp_data, arch);
    let args = std::mem::offset_of!(libc::seccomp_data, args);
    let (report, allow) = (libc::SECCOMP_RET_USER_NOTIF, libc::SECCOMP_RET_ALLOW);

    let mut prog = vec![load(arch), equal(AUDIT_ARCH_X86_64, 1, 0), ret(allow), load(nr)];
    // Open calls: only when the flags, which are in a register, ask to write.
    for (call, flags_arg) in [(libc::SYS_openat, 2), (libc::SYS_open, 1)] {
        prog.extend([
            equal(call as u32, 0, 4),
            load(args + 8 * flags_arg),
            any_bit(WRITE_FLAGS, 0, 1),
            ret(report),
            ret(allow),
        ]);
    }
    for call in [
        libc::SYS_openat2, // its flags are in memory: the helper reads them
        libc::SYS_creat,
        libc::SYS_truncate,
        libc::SYS_rename,
        libc::SYS_renameat,
        libc::SYS_renameat2,
        libc::SYS_unlink,
        libc::SYS_unlinkat,
        libc::SYS_link,
        libc::SYS_linkat,
        libc::SYS_symlink,
        libc::SYS_symlinkat,
        libc::SYS_mknod,
        libc::SYS_mknodat,
    ] {
        prog.extend([equal(call as u32, 0, 1), ret(report)]);
    }
    // Files opened through a ring are not reported. Without rings programs
    // use the ordinary calls: every Node program asks for one when it starts.
    let refuse = libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32;
    prog.extend([equal(libc::SYS_io_uring_setup as u32, 0, 1), ret(refuse)]);
    prog.push(ret(allow));
    prog
}

/// Install `prog` in this process and send its listener over `sock`. Runs in
/// the forked child before `exec`: system calls only, no allocation. When the
/// filter cannot be installed the helper is told, and the command runs
/// untraced.
pub(super) fn install(prog: &[libc::sock_filter], sock: RawFd) -> io::Result<()> {
    let fprog = libc::sock_fprog {
        len: prog.len() as libc::c_ushort,
        filter: prog.as_ptr().cast_mut(),
    };
    let set = |flags: libc::c_ulong| {
        // SAFETY: `fprog` points to `prog`, which outlives the call; the
        // kernel copies it and does not write to it.
        unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                flags,
                &fprog as *const libc::sock_fprog,
            )
        }
    };
    // Reading `errno` through the standard library does not allocate.
    let errno = || io::Error::last_os_error().raw_os_error().unwrap_or(0);

    // SAFETY: a plain system call without pointers.
    let locked = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } == 0;
    let mut listener = -1;
    if locked {
        let new = libc::SECCOMP_FILTER_FLAG_NEW_LISTENER;
        listener = set(new | libc::SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV);
        if listener < 0 && errno() == libc::EINVAL {
            listener = set(new); // before Linux 5.19
        }
    }
    if listener < 0 {
        // `EBUSY`: an outer tracer already watches this process.
        let _ = send(sock, &[FAILED, errno() as u8], None);
        return Ok(());
    }
    // From here on every write needs somebody who answers, so without the
    // helper the command must not start.
    send(sock, &[ATTACHED, 0], Some(listener as RawFd))
}

/// Send one message, with a descriptor if there is one. Does not allocate.
pub(super) fn send(sock: RawFd, bytes: &[u8], fd: Option<RawFd>) -> io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    let mut space = [0u64; 4]; // aligned, and larger than CMSG_SPACE(4)
    // SAFETY: all-zero is a valid `msghdr`.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if let Some(fd) = fd {
        msg.msg_control = space.as_mut_ptr().cast();
        // SAFETY: `space` is aligned and has room for one header with one
        // descriptor, so the first header exists and its data can be written.
        unsafe {
            msg.msg_controllen = libc::CMSG_SPACE(4) as _;
            let header = libc::CMSG_FIRSTHDR(&msg);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(4) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(header).cast::<RawFd>(), fd);
        }
    }
    // SAFETY: `msg` points to `iov`, `bytes` and `space`, which all live here.
    if unsafe { libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) enum Received {
    /// The message's length, and the descriptor that came with it.
    Message(usize, Option<OwnedFd>),
    /// Nothing to read just now.
    Nothing,
    /// The other end is closed.
    Closed,
}

pub(super) fn receive(sock: RawFd, buf: &mut [u8], flags: libc::c_int) -> Received {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut space = [0u64; 4];
    // SAFETY: all-zero is a valid `msghdr`.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = space.as_mut_ptr().cast();
    msg.msg_controllen = std::mem::size_of_val(&space) as _;
    // SAFETY: `msg` points to `iov`, `buf` and `space`, which all live here.
    let n = unsafe { libc::recvmsg(sock, &mut msg, flags | libc::MSG_CMSG_CLOEXEC) };
    match n {
        0 => return Received::Closed,
        n if n < 0 => {
            return match io::Error::last_os_error().kind() {
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => Received::Nothing,
                _ => Received::Closed,
            };
        }
        _ => {}
    }
    // SAFETY: the kernel filled `space` with whole headers; a header of type
    // `SCM_RIGHTS` holds a descriptor that is now ours alone.
    let fd = unsafe {
        let header = libc::CMSG_FIRSTHDR(&msg);
        (!header.is_null() && (*header).cmsg_type == libc::SCM_RIGHTS).then(|| {
            let raw = std::ptr::read_unaligned(libc::CMSG_DATA(header).cast::<RawFd>());
            OwnedFd::from_raw_fd(raw)
        })
    };
    Received::Message(n as usize, fd)
}

/// Wait until `sock` has something to read; `false` after `timeout_ms`.
pub(super) fn readable(sock: &OwnedFd, timeout_ms: i32) -> bool {
    poll_one(sock, libc::POLLIN, timeout_ms) & libc::POLLIN != 0
}

/// The events of one descriptor; 0 when there are none within `timeout_ms`.
/// A signal, such as the one for a child that ended, does not end the wait.
pub(super) fn poll_one(fd: &OwnedFd, events: libc::c_short, timeout_ms: i32) -> libc::c_short {
    let began = Instant::now();
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events,
        revents: 0,
    };
    loop {
        let waited = i32::try_from(began.elapsed().as_millis()).unwrap_or(i32::MAX);
        let left = timeout_ms.saturating_sub(waited).max(0);
        // SAFETY: one valid `pollfd`, and a count of one.
        let n = unsafe { libc::poll(&mut poll, 1, left) };
        if n > 0 {
            return poll.revents;
        }
        if n == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return 0;
        }
    }
}
