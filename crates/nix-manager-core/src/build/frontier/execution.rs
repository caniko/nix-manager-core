//! Cancellation keeps worker process groups and retained graph lifetimes aligned.
use super::*;
use std::collections::VecDeque;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub(super) enum Stderr {
    Tail,
    Plan,
    Match(String),
}

pub(super) struct Worker {
    child: Child,
    reaped: bool,
    stopped: Arc<AtomicBool>,
    stderr: Option<JoinHandle<Result<Capture>>>,
}

impl Worker {
    pub(super) fn spawn(command: &mut Command, stderr: Stderr) -> Result<Self> {
        let child = command
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .context("start bounded Nix command")?;
        let mut worker = Self {
            child,
            reaped: false,
            stopped: Arc::new(AtomicBool::new(false)),
            stderr: None,
        };
        let pipe = worker.child.stderr.take().expect("piped stderr");
        let pipe = Pipe::new(pipe, Arc::clone(&worker.stopped))?;
        worker.stderr = Some(thread::Builder::new().spawn(move || {
            let mut reader = TailReader {
                reader: pipe,
                bytes: VecDeque::new(),
                truncated: false,
            };
            let mut matched = false;
            let builds = match stderr {
                Stderr::Tail => Ok(BTreeSet::new()),
                Stderr::Plan => plan::parse(BufReader::new(&mut reader)),
                Stderr::Match(needle) => {
                    matched = contains(&mut reader, needle.as_bytes())?;
                    Ok(BTreeSet::new())
                }
            };
            // A malformed plan must not stop the drain or hide a command failure.
            io::copy(&mut reader, &mut io::sink())?;
            Ok(Capture {
                bytes: reader.bytes,
                truncated: reader.truncated,
                matched,
                builds,
            })
        })?);
        Ok(worker)
    }

    pub(super) fn stdout(&mut self) -> io::Result<impl Read + Send> {
        let pipe = self.child.stdout.take().expect("piped stdout");
        Pipe::new(pipe, Arc::clone(&self.stopped))
    }

    pub(super) fn valid_path(command: &mut Command, path: &str) -> Result<bool> {
        let worker = Self::spawn(
            command,
            Stderr::Match(format!("path '{path}' is not valid")),
        )?;
        let (status, capture) = worker.complete(None, None)?;
        if status.success() {
            return Ok(true);
        }
        if capture.matched {
            return Ok(false);
        }
        capture.fail(status, "existing output has no valid store evidence")
    }

    pub(super) fn finish(
        self,
        cancel: Option<&AtomicBool>,
        deadline: Option<Instant>,
        failure: &str,
    ) -> Result<BTreeSet<String>> {
        let (status, capture) = self.complete(cancel, deadline)?;
        if !status.success() {
            return capture.fail(status, failure);
        }
        capture.builds
    }

    fn complete(
        mut self,
        cancel: Option<&AtomicBool>,
        deadline: Option<Instant>,
    ) -> Result<(ExitStatus, Capture)> {
        let result = self.wait(cancel, deadline);
        self.stopped.store(true, Ordering::Release);
        let capture = self.stderr.take().expect("started stderr reader").join();
        Ok((result?, capture.expect("stderr reader panicked")?))
    }

    fn wait(
        &mut self,
        cancel: Option<&AtomicBool>,
        deadline: Option<Instant>,
    ) -> Result<ExitStatus> {
        let block = cancel.is_none() && deadline.is_none();
        let mut interrupted = None;
        loop {
            if interrupted.is_none() && cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                self.signal(libc::SIGINT);
                interrupted = Some(Instant::now());
            }
            let timed_out = deadline.is_some_and(|until| Instant::now() >= until);
            if timed_out
                || interrupted.is_some_and(|since| since.elapsed() >= Duration::from_secs(10))
                || self.exited(block)?
            {
                self.signal(libc::SIGKILL);
                if interrupted.is_some() || timed_out {
                    let cleanup_deadline = Instant::now() + Duration::from_secs(10);
                    while group_is_live(self.child.id())? {
                        ensure!(
                            Instant::now() < cleanup_deadline,
                            "stopped Nix process group did not drain"
                        );
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                let status = self.child.wait().context("reap Nix command")?;
                self.reaped = true;
                ensure!(
                    interrupted.is_none(),
                    "Nix worker cancelled after process-group cleanup"
                );
                ensure!(!timed_out, "Nix derivation query deadline exceeded");
                return Ok(status);
            }
            let interval = Duration::from_millis(10);
            thread::sleep(deadline.map_or(interval, |until| {
                interval.min(until.saturating_duration_since(Instant::now()))
            }));
        }
    }

    fn exited(&self, block: bool) -> io::Result<bool> {
        // Observe without reaping: the group's ID stays ours until after SIGKILL.
        let flags = libc::WEXITED | libc::WNOWAIT | if block { 0 } else { libc::WNOHANG };
        let pid = self.child.id();
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        loop {
            // SAFETY: info points to writable siginfo_t storage for this call.
            let result = unsafe { libc::waitid(libc::P_PID, pid, info.as_mut_ptr(), flags) };
            if result == 0 {
                // SAFETY: waitid supplies SIGCHLD info for an exited child.
                // With WNOHANG and no exit, si_pid is zero.
                return Ok(unsafe { info.assume_init_ref().si_pid() } != 0);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
            if !block {
                return Ok(false);
            }
        }
    }

    fn signal(&self, signal: libc::c_int) {
        // The unreaped child created its own process group before exec.
        unsafe { libc::kill(-(self.child.id() as i32), signal) };
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if !self.reaped {
            self.signal(libc::SIGKILL);
            let _ = self.child.wait();
        }
        if let Some(reader) = self.stderr.take() {
            let _ = reader.join();
        }
    }
}

// A descendant can outlive the timeout wrapper or leave its process group.
// Once the controller stops, read only the bytes already queued in the pipe.
struct Pipe<R> {
    reader: R,
    stopped: Arc<AtomicBool>,
    remaining: Option<usize>,
}

impl<R: AsRawFd> Pipe<R> {
    fn new(reader: R, stopped: Arc<AtomicBool>) -> io::Result<Self> {
        if unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            reader,
            stopped,
            remaining: None,
        })
    }
}

impl<R: Read + AsRawFd> Read for Pipe<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let fd = self.reader.as_raw_fd();
        loop {
            if self.remaining.is_none() && self.stopped.load(Ordering::Acquire) {
                let mut available: libc::c_int = 0;
                if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut available) } == -1 {
                    return Err(io::Error::last_os_error());
                }
                self.remaining = Some(available as usize);
            }
            let len = buffer.len().min(self.remaining.unwrap_or(usize::MAX));
            if len == 0 {
                return Ok(0);
            }
            match self.reader.read(&mut buffer[..len]) {
                Ok(count) => {
                    if let Some(remaining) = &mut self.remaining {
                        *remaining -= count;
                    }
                    return Ok(count);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let mut pipe = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    if unsafe { libc::poll(&mut pipe, 1, 50) } == -1 {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::Interrupted {
                            return Err(error);
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl Native {
    /// Execute a local exact-output worker with bounded signal cleanup. The
    /// caller must keep retained graph roots alive until this function returns.
    pub fn realise_cancellable(&self, node: &Node, cancel: &AtomicBool) -> Result<()> {
        let mut args = self.build_args(false, node.restore_only);
        args.push(node.output.installable()?);
        self.command_cancellable(&args, cancel, "Nix realization failed")?;
        ensure!(
            self.valid(&node.path)?,
            "Nix returned without the requested output {}",
            node.path
        );
        Ok(())
    }

    pub(super) fn command_cancellable(
        &self,
        args: &[String],
        cancel: &AtomicBool,
        failure: &str,
    ) -> Result<()> {
        let mut command = self.timed_command(args, self.timeout_seconds)?;
        ensure!(
            !cancel.load(Ordering::SeqCst),
            "Nix worker cancelled before execution"
        );
        command.stdout(Stdio::null());
        Worker::spawn(&mut command, Stderr::Tail)?.finish(Some(cancel), None, failure)?;
        Ok(())
    }
}

const STDERR_TAIL_BYTES: usize = 64 * 1024;
const TRUNCATED: &str = "[earlier stderr truncated]\n";

struct Capture {
    bytes: VecDeque<u8>,
    truncated: bool,
    matched: bool,
    builds: Result<BTreeSet<String>>,
}

impl Capture {
    fn fail<T>(mut self, status: ExitStatus, failure: &str) -> Result<T> {
        let marker = if self.truncated { TRUNCATED } else { "" };
        bail!(
            "{failure} ({status}): {marker}{}",
            String::from_utf8_lossy(self.bytes.make_contiguous())
        )
    }
}

fn contains(mut reader: impl Read, needle: &[u8]) -> io::Result<bool> {
    let mut bytes = vec![0; 8192 + needle.len() - 1];
    let mut carry = 0;
    loop {
        let count = reader.read(&mut bytes[carry..])?;
        if count == 0 {
            return Ok(false);
        }
        let end = carry + count;
        if bytes[..end]
            .windows(needle.len())
            .any(|window| window == needle)
        {
            return Ok(true);
        }
        // Keep only the suffix that could start a match on the next read.
        carry = end.min(needle.len() - 1);
        bytes.copy_within(end - carry..end, 0);
    }
}

struct TailReader<R> {
    reader: R,
    bytes: VecDeque<u8>,
    truncated: bool,
}

impl<R: Read> Read for TailReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let len = self.reader.read(buffer)?;
        let keep = len.min(STDERR_TAIL_BYTES);
        if keep != 0 {
            if self.bytes.is_empty() {
                self.bytes.reserve_exact(STDERR_TAIL_BYTES);
            }
            let discard = (self.bytes.len() + keep).saturating_sub(STDERR_TAIL_BYTES);
            self.truncated |= discard != 0 || keep != len;
            self.bytes.drain(..discard);
            self.bytes.extend(&buffer[len - keep..len]);
        }
        Ok(len)
    }
}

fn group_is_live(group: u32) -> Result<bool> {
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
            continue;
        }
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((_, fields)) = stat.rsplit_once(") ") else {
            continue;
        };
        let fields: Vec<_> = fields.split_whitespace().take(3).collect();
        if fields.len() == 3 && fields[0] != "Z" && fields[2].parse::<u32>().ok() == Some(group) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn noisy_worker_discards_stdout_and_reports_only_the_stderr_tail_on_failure() {
        let root = tempfile::tempdir().unwrap();
        let nix = root.path().join("nix");
        let timeout = root.path().join("timeout");
        fs::write(&timeout, "#!/bin/sh\nshift 3\nexec \"$@\"\n").unwrap();
        fs::write(
            &nix,
            "#!/bin/sh\n\
             test -c /dev/stdout || exit 99\n\
             printf 'early-marker\\n' >&2\n\
             i=0\n\
             while [ \"$i\" -lt 4096 ]; do\n\
                 printf 'noisy stdout abcdefghijklmnopqrstuvwxyz\\n'\n\
                 printf 'abcdefghijklmnopqrstuvwxyz\\n' >&2\n\
                 i=$((i + 1))\n\
             done\n\
             printf 'last-marker\\n' >&2\n\
             sleep 30 &\n\
             exit \"$1\"\n",
        )
        .unwrap();
        for path in [&nix, &timeout] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let native = Native {
            nix,
            timeout,
            timeout_seconds: 2,
            query_timeout_seconds: 1,
            system: "x86_64-linux".into(),
            gc_roots: root.path().into(),
            substitutes: false,
        };
        let cancel = AtomicBool::new(false);
        let run =
            |status: &str| native.command_cancellable(&[status.into()], &cancel, "worker failed");
        run("0").unwrap();
        let error = run("7").unwrap_err().to_string();
        let tail = error
            .strip_prefix(&format!("worker failed (exit status: 7): {TRUNCATED}"))
            .expect("exit status and truncation marker");
        assert_eq!(tail.len(), STDERR_TAIL_BYTES);
        assert!(tail.ends_with("last-marker\n"));
        assert!(!tail.contains("early-marker"));
        assert!(!tail.contains("noisy stdout"));
    }

    #[test]
    fn cancellation_drains_the_owned_process_group_before_returning() {
        let root = tempfile::tempdir().unwrap();
        let pidfile = root.path().join("descendant");
        let timeout = root.path().join("timeout");
        fs::write(&timeout, "#!/bin/sh\nshift 3\nexec \"$@\"\n").unwrap();
        fs::set_permissions(&timeout, fs::Permissions::from_mode(0o700)).unwrap();
        let native = Native {
            nix: "/bin/sh".into(),
            timeout,
            timeout_seconds: 2,
            query_timeout_seconds: 1,
            system: "x86_64-linux".into(),
            gc_roots: root.path().into(),
            substitutes: false,
        };
        let args = [
            "-c",
            r#"trap 'exit 0' INT TERM
/bin/sh -c 'trap "" INT; printf "%s\n" "$$" > "$1"; exec sleep 30' descendant "$1" &
wait"#,
            "worker",
            pidfile.to_str().unwrap(),
        ]
        .map(String::from);
        let started = Instant::now();
        let cancel = AtomicBool::new(false);
        let (error, pid) = thread::scope(|scope| {
            let ready = scope.spawn(|| {
                // The descendant reports readiness after making SIGINT insufficient.
                let ready_by = Instant::now() + Duration::from_secs(5);
                let pid = loop {
                    if let Some(pid) = fs::read_to_string(&pidfile)
                        .ok()
                        .and_then(|value| value.strip_suffix('\n')?.parse::<u32>().ok())
                    {
                        break Some(pid);
                    }
                    if Instant::now() >= ready_by {
                        break None;
                    }
                    thread::sleep(Duration::from_millis(10));
                };
                cancel.store(true, Ordering::SeqCst);
                pid
            });
            let error = native
                .command_cancellable(&args, &cancel, "Nix realization failed")
                .unwrap_err();
            (error, ready.join().unwrap())
        });
        assert!(error.to_string().contains("cancelled"), "{error:#}");
        let pid = pid.expect("worker did not start a descendant");
        assert!(started.elapsed() < Duration::from_secs(12));
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => assert!(
                stat.rsplit_once(") ").unwrap().1.starts_with(['Z', 'X']),
                "descendant remained live after cancellation"
            ),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => panic!("read descendant status: {error}"),
        }
    }
}
