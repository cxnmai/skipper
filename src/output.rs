//! Broken-pipe-tolerant standard output handling for `--bar` mode.
//!
//! When `--bar` is launched by a wrapper or desktop session whose stdout/stderr
//! pipe closes while the bar is still alive, Rust's standard `println!` /
//! `eprintln!` macros panic on `BrokenPipe`.
//!
//! In bar mode, this module suppresses broken-pipe write errors and redirects
//! the dead standard stream to `/dev/null` so
//! subsequent writes from third-party crates and child processes also stop
//! hitting the closed pipe. Outside bar mode, standard print behavior and
//! error handling are preserved unchanged.

use std::{
    fmt,
    io::{self, Write},
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
};

static BAR_OUTPUT: AtomicBool = AtomicBool::new(false);
static STDOUT_DETACHED: AtomicBool = AtomicBool::new(false);
static STDERR_DETACHED: AtomicBool = AtomicBool::new(false);

/// Standard output stream managed by this module.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    const fn name(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

static STDOUT_RESERVED: AtomicBool = AtomicBool::new(false);

/// Send `println!` output to stderr, leaving stdout to a protocol such as MCP.
/// The macros only reach these writers in bar mode, whose handling of closed
/// pipes also suits a server that its client may drop.
pub fn reserve_stdout() {
    STDOUT_RESERVED.store(true, Ordering::Release);
    enable_bar_mode();
}

/// Enable broken-pipe suppression and null redirection for `--bar` mode.
pub fn enable_bar_mode() {
    BAR_OUTPUT.store(true, Ordering::Release);
}

/// Returns whether `--bar` broken-pipe handling is currently active.
pub fn is_bar_mode() -> bool {
    BAR_OUTPUT.load(Ordering::Acquire)
}

/// Returns whether stdout has been detached after encountering a broken pipe.
pub fn is_stdout_detached() -> bool {
    STDOUT_DETACHED.load(Ordering::Acquire)
}

/// Returns whether stderr has been detached after encountering a broken pipe.
pub fn is_stderr_detached() -> bool {
    STDERR_DETACHED.load(Ordering::Acquire)
}

/// Returns whether `err` represents a closed output pipe.
pub fn is_broken_pipe(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::BrokenPipe
}

fn detached_flag(stream: Stream) -> &'static AtomicBool {
    match stream {
        Stream::Stdout => &STDOUT_DETACHED,
        Stream::Stderr => &STDERR_DETACHED,
    }
}

fn detach_stream(stream: Stream) {
    if !detached_flag(stream).swap(true, Ordering::AcqRel) {
        let _ = redirect_stream_to_null(stream);
    }
}

fn write_stream_args<W: Write>(
    writer: &mut W,
    args: fmt::Arguments<'_>,
    newline: bool,
) -> io::Result<()> {
    if newline {
        writeln!(writer, "{args}")
    } else {
        writer.write_fmt(args)
    }
}

fn write_stream_newline<W: Write>(writer: &mut W) -> io::Result<()> {
    writeln!(writer)
}

fn finish_write<F>(result: io::Result<()>, bar_mode: bool, stream: Stream, on_broken_pipe: F)
where
    F: FnOnce(Stream),
{
    if let Err(err) = result {
        if bar_mode && is_broken_pipe(&err) {
            on_broken_pipe(stream);
            return;
        }
        panic!("failed printing to {}: {err}", stream.name());
    }
}

#[doc(hidden)]
pub fn write_stdout(args: fmt::Arguments<'_>) {
    if STDOUT_RESERVED.load(Ordering::Acquire) {
        return write_stderr(args);
    }
    let result = {
        let mut stdout = io::stdout().lock();
        write_stream_args(&mut stdout, args, false)
    };
    finish_write(result, is_bar_mode(), Stream::Stdout, detach_stream);
}

#[doc(hidden)]
pub fn write_stdout_line(args: fmt::Arguments<'_>) {
    if STDOUT_RESERVED.load(Ordering::Acquire) {
        return write_stderr_line(args);
    }
    let result = {
        let mut stdout = io::stdout().lock();
        write_stream_args(&mut stdout, args, true)
    };
    finish_write(result, is_bar_mode(), Stream::Stdout, detach_stream);
}

#[doc(hidden)]
pub fn write_stdout_newline() {
    if STDOUT_RESERVED.load(Ordering::Acquire) {
        return write_stderr_newline();
    }
    let result = {
        let mut stdout = io::stdout().lock();
        write_stream_newline(&mut stdout)
    };
    finish_write(result, is_bar_mode(), Stream::Stdout, detach_stream);
}

#[doc(hidden)]
pub fn write_stderr(args: fmt::Arguments<'_>) {
    let result = {
        let mut stderr = io::stderr().lock();
        write_stream_args(&mut stderr, args, false)
    };
    finish_write(result, is_bar_mode(), Stream::Stderr, detach_stream);
}

#[doc(hidden)]
pub fn write_stderr_line(args: fmt::Arguments<'_>) {
    let result = {
        let mut stderr = io::stderr().lock();
        write_stream_args(&mut stderr, args, true)
    };
    finish_write(result, is_bar_mode(), Stream::Stderr, detach_stream);
}

#[doc(hidden)]
pub fn write_stderr_newline() {
    let result = {
        let mut stderr = io::stderr().lock();
        write_stream_newline(&mut stderr)
    };
    finish_write(result, is_bar_mode(), Stream::Stderr, detach_stream);
}

fn should_use_null_child_stderr(
    bar_mode: bool,
    stderr_detached: bool,
    probe_broken: impl FnOnce() -> bool,
) -> bool {
    bar_mode && (stderr_detached || probe_broken())
}

/// Returns the stderr configuration to attach to spawned child processes.
///
/// Outside bar mode, children inherit stderr normally. In bar mode, if stderr
/// has already detached or probes as broken/missing, children receive
/// `Stdio::null()` so helpers like `skipper-rtc` do not inherit a dead pipe.
pub fn child_stderr() -> Stdio {
    if should_use_null_child_stderr(
        is_bar_mode(),
        is_stderr_detached(),
        probe_and_detach_broken_stderr,
    ) {
        Stdio::null()
    } else {
        Stdio::inherit()
    }
}

fn open_null_file() -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new().write(true).open("/dev/null")
}

fn redirect_stream_to_null(stream: Stream) -> io::Result<()> {
    let null = open_null_file()?;
    match stream {
        Stream::Stdout => rustix::stdio::dup2_stdout(&null).map_err(io::Error::from),
        Stream::Stderr => rustix::stdio::dup2_stderr(&null).map_err(io::Error::from),
    }
}

fn is_fd_broken_or_invalid(fd: rustix::fd::BorrowedFd<'_>) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let mut fds = [PollFd::new(&fd, PollFlags::empty())];
    let zero = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    match poll(&mut fds, Some(&zero)) {
        Ok(_) => {
            let broken_flags = PollFlags::ERR | PollFlags::NVAL;

            fds[0].revents().intersects(broken_flags)
        }
        Err(_) => false,
    }
}

fn probe_and_detach_broken_stderr() -> bool {
    if is_fd_broken_or_invalid(rustix::stdio::stderr()) {
        detach_stream(Stream::Stderr);
        true
    } else {
        false
    }
}

/// Drop-in replacement for `std::print!` that suppresses broken pipes in bar mode.
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {{
        if $crate::output::is_bar_mode() {
            $crate::output::write_stdout(::std::format_args!($($arg)*));
        } else {
            ::std::print!($($arg)*);
        }
    }};
}

/// Drop-in replacement for `std::println!` that suppresses broken pipes in bar mode.
#[macro_export]
macro_rules! println {
    () => {{
        if $crate::output::is_bar_mode() {
            $crate::output::write_stdout_newline();
        } else {
            ::std::println!();
        }
    }};
    ($($arg:tt)+) => {{
        if $crate::output::is_bar_mode() {
            $crate::output::write_stdout_line(::std::format_args!($($arg)+));
        } else {
            ::std::println!($($arg)+);
        }
    }};
}

/// Drop-in replacement for `std::eprint!` that suppresses broken pipes in bar mode.
#[macro_export]
macro_rules! eprint {
    ($($arg:tt)*) => {{
        if $crate::output::is_bar_mode() {
            $crate::output::write_stderr(::std::format_args!($($arg)*));
        } else {
            ::std::eprint!($($arg)*);
        }
    }};
}

/// Drop-in replacement for `std::eprintln!` that suppresses broken pipes in bar mode.
#[macro_export]
macro_rules! eprintln {
    () => {{
        if $crate::output::is_bar_mode() {
            $crate::output::write_stderr_newline();
        } else {
            ::std::eprintln!();
        }
    }};
    ($($arg:tt)+) => {{
        if $crate::output::is_bar_mode() {
            $crate::output::write_stderr_line(::std::format_args!($($arg)+));
        } else {
            ::std::eprintln!($($arg)+);
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct FailingWriter {
        error_factory: fn() -> io::Error,
    }

    impl FailingWriter {
        fn new(error_factory: fn() -> io::Error) -> Self {
            Self { error_factory }
        }
    }

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err((self.error_factory)())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn writes_formatted_inline_and_empty_lines() {
        let mut buf = Vec::new();
        write_stream_args(&mut buf, format_args!("hello {}", 42), true).unwrap();
        write_stream_newline(&mut buf).unwrap();
        write_stream_args(&mut buf, format_args!("inline"), false).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "hello 42\n\ninline");
    }

    #[test]
    fn broken_pipe_classification_matches_only_pipe_errors() {
        assert!(is_broken_pipe(&io::Error::new(
            io::ErrorKind::BrokenPipe,
            "pipe closed"
        )));
        assert!(!is_broken_pipe(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "denied"
        )));
        assert!(!is_broken_pipe(&io::Error::other("other")));
    }

    #[test]
    fn bar_mode_suppresses_broken_pipe_and_detaches_stream() {
        let mut stdout_writer =
            FailingWriter::new(|| io::Error::new(io::ErrorKind::BrokenPipe, "closed stdout"));
        let mut detached_stdout = None;
        let res = write_stream_args(&mut stdout_writer, format_args!("msg"), true);
        finish_write(res, true, Stream::Stdout, |s| detached_stdout = Some(s));
        assert_eq!(detached_stdout, Some(Stream::Stdout));

        let mut stderr_writer =
            FailingWriter::new(|| io::Error::new(io::ErrorKind::BrokenPipe, "closed stderr"));
        let mut detached_stderr = None;
        let res = write_stream_newline(&mut stderr_writer);
        finish_write(res, true, Stream::Stderr, |s| detached_stderr = Some(s));
        assert_eq!(detached_stderr, Some(Stream::Stderr));
    }

    #[test]
    #[should_panic(expected = "failed printing to stderr")]
    fn bar_mode_still_panics_on_non_broken_pipe_error() {
        let mut writer =
            FailingWriter::new(|| io::Error::new(io::ErrorKind::PermissionDenied, "denied"));
        let res = write_stream_args(&mut writer, format_args!("msg"), true);
        finish_write(res, true, Stream::Stderr, |_| {
            panic!("should not detach on non-broken-pipe error")
        });
    }

    #[test]
    #[should_panic(expected = "failed printing to stdout")]
    fn non_bar_mode_panics_on_broken_pipe() {
        let mut writer = FailingWriter::new(|| io::Error::new(io::ErrorKind::BrokenPipe, "closed"));
        let res = write_stream_args(&mut writer, format_args!("msg"), true);
        finish_write(res, false, Stream::Stdout, |_| {
            panic!("should not detach outside bar mode")
        });
    }

    #[test]
    fn real_closed_pipe_behavior_and_probe() {
        let (reader, mut writer) = io::pipe().unwrap();

        {
            use std::os::fd::AsFd;
            assert!(!is_fd_broken_or_invalid(writer.as_fd()));
        }

        drop(reader);

        {
            use std::os::fd::AsFd;
            assert!(is_fd_broken_or_invalid(writer.as_fd()));
        }

        // In bar mode, writing to the closed pipe is suppressed and triggers detach.
        let mut detached = None;
        let res = write_stream_args(&mut writer, format_args!("hello"), true);
        assert!(res.is_err());
        finish_write(res, true, Stream::Stdout, |s| detached = Some(s));
        assert_eq!(detached, Some(Stream::Stdout));

        // Outside bar mode, writing to the closed pipe still panics.
        let res = write_stream_newline(&mut writer);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            finish_write(res, false, Stream::Stdout, |_| {});
        }))
        .is_err();
        assert!(panicked);

        // On Unix, redirecting the dead pipe fd to /dev/null restores succeeding writes.

        {
            use std::os::fd::{AsFd, OwnedFd};
            let null = open_null_file().unwrap();
            let mut owned: OwnedFd = writer.into();
            rustix::io::dup2(&null, &mut owned).unwrap();
            let mut redirected: std::fs::File = owned.into();
            assert!(!is_fd_broken_or_invalid(redirected.as_fd()));
            write_stream_args(&mut redirected, format_args!("after redirect"), true).unwrap();
        }
    }

    #[test]
    fn child_stderr_policy_only_silences_broken_or_detached_bar_stderr() {
        assert!(!should_use_null_child_stderr(false, true, || {
            panic!("probe must not run outside bar mode")
        }));
        assert!(should_use_null_child_stderr(true, true, || {
            panic!("probe must not run once stderr is already detached")
        }));
        assert!(should_use_null_child_stderr(true, false, || true));
        assert!(!should_use_null_child_stderr(true, false, || false));
    }

    #[test]
    fn macros_handle_zero_arg_and_formatted_calls_without_import_pollution() {
        // `Write` is already imported in this module; macro invocations must
        // never inject a duplicate `use std::io::Write` or fail on 0-arg calls.
        let mut sink = Vec::new();
        writeln!(&mut sink, "check").unwrap();
        assert_eq!(sink, b"check\n");

        println!();
        println!("formatted {}", 1);
        print!("{}", "");
        eprintln!();
        eprintln!("formatted {}", 2);
        eprint!("{}", "");
    }
}
