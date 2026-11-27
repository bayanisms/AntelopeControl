//! Bounded stock AFX2DAW POSIX FIFO envelopes. No HID or channel allocation.
//!
//! Creating a transport does not establish plugin identity, audio transport or
//! ownership of an AFX strip. The application must supply those lifecycle rules.
use crate::afx2daw::wire::{CONTROL_EVENT, HEADER_BYTES, MAX_PAYLOAD_BYTES};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub const MAX_REPLY_BYTES: usize = 256 * 1024;
const CHUNK_BYTES: usize = 4096;

/// Stock VirtualEvents values. These are transport envelopes; accepting one
/// does not authorize its UI/automation payload or any hardware mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Event {
    Mouse = 1,
    Json = 2,
    Control = 4,
    Menu = 16,
    Parameter = 32,
    Command = 64,
}
impl TryFrom<u8> for Event {
    type Error = io::Error;
    fn try_from(value: u8) -> io::Result<Self> {
        match value {
            1 => Ok(Self::Mouse),
            2 => Ok(Self::Json),
            4 => Ok(Self::Control),
            16 => Ok(Self::Menu),
            32 => Ok(Self::Parameter),
            64 => Ok(Self::Command),
            _ => Err(invalid("unknown stock FIFO event")),
        }
    }
}
const CONTROL_INPUT: &[u8] = &[CONTROL_EVENT];
const TUNNEL_INPUT: &[u8] = &[1, 2, 32, 64];

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
fn corrupt(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// A timeout with an incomplete message poisons the endpoint: late bytes must
/// never be credited to the next exchange. Empty idle timeouts are harmless.
#[derive(Default)]
struct Decoder {
    buffered: Vec<u8>,
    poisoned: bool,
}

impl Decoder {
    fn next(&mut self, events: &[u8]) -> io::Result<Option<Vec<u8>>> {
        if self.poisoned {
            return Err(corrupt("FIFO endpoint is quarantined"));
        }
        if self.buffered.len() < HEADER_BYTES {
            return Ok(None);
        }
        let length = u32::from_le_bytes(self.buffered[..4].try_into().expect("header")) as usize;
        if length > MAX_PAYLOAD_BYTES || !events.contains(&self.buffered[4]) {
            self.poisoned = true;
            return Err(corrupt("invalid FIFO payload length or event"));
        }
        let end = HEADER_BYTES + length;
        if self.buffered.len() < end {
            return Ok(None);
        }
        let frame = self.buffered.drain(..end).collect();
        Ok(Some(frame))
    }

    fn push(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.poisoned
            || bytes.len() > CHUNK_BYTES
            || self.buffered.len() + bytes.len() > MAX_PAYLOAD_BYTES + HEADER_BYTES + CHUNK_BYTES
        {
            self.poisoned = true;
            return Err(corrupt("FIFO receive buffer limit exceeded"));
        }
        self.buffered.extend_from_slice(bytes);
        Ok(())
    }

    fn timeout(&mut self) -> io::Result<Option<Vec<u8>>> {
        if self.buffered.is_empty() {
            Ok(None)
        } else {
            self.poisoned = true;
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "incomplete FIFO message timed out",
            ))
        }
    }
}

#[derive(Clone, Copy)]
pub enum DirectoryPolicy {
    /// Caller-owned 0700 directory, used by the headless fixture and tests.
    Private,
    /// The actual canonical /tmp directory used by the stock plugin. Its
    /// sticky bit and root ownership are checked. The control server holds a
    /// separate lifetime lock and may adopt same-user, mode0666 FIFOs created
    /// by the native plugin before the server starts.
    StockTemporary,
}

#[derive(Clone, Copy)]
struct Identity {
    device: libc::dev_t,
    inode: libc::ino_t,
}

struct OwnedPipe {
    name: CString,
    identity: Identity,
    file: File,
    created: bool,
    original_mode: Option<libc::mode_t>,
    mode_restricted: bool,
}

struct ServerLease {
    name: CString,
    identity: Identity,
    _file: File,
}

/// One server-side control or dedicated-strip FIFO pair. Opens O_RDWR like the
/// stock POSIX adapter; peer exit is therefore not a channel-release signal.
/// Drop checks inode identity before removing names; observed replacements are
/// left alone. Directory permissions provide the filesystem ownership boundary.
pub struct FifoPair {
    directory: File,
    server_lease: Option<ServerLease>,
    input: Option<OwnedPipe>,
    output: Option<OwnedPipe>,
    incoming_events: &'static [u8],
    decoder: Decoder,
    partial_since: Option<Instant>,
    quarantined: bool,
    committed: bool,
}

impl FifoPair {
    pub fn control(directory: &Path, policy: DirectoryPolicy) -> io::Result<Self> {
        Self::create(
            directory,
            policy,
            "ANTELOPE_CONTROL_PIPE_IN",
            "ANTELOPE_CONTROL_PIPE_OUT",
            CONTROL_INPUT,
            matches!(policy, DirectoryPolicy::StockTemporary),
        )
    }

    pub fn tunnel(directory: &Path, policy: DirectoryPolicy, master: u8) -> io::Result<Self> {
        if !(4..=35).contains(&master) {
            return Err(invalid("dedicated tunnel master must be 4..35"));
        }
        Self::create(
            directory,
            policy,
            &format!("ANTELOPE_EVENT_IN_PIPE{master}"),
            &format!("ANTELOPE_EVENT_OUT_PIPE{master}"),
            TUNNEL_INPUT,
            matches!(policy, DirectoryPolicy::StockTemporary),
        )
    }

    fn create(
        directory: &Path,
        policy: DirectoryPolicy,
        input: &str,
        output: &str,
        events: &'static [u8],
        adopt_native: bool,
    ) -> io::Result<Self> {
        // Canonicalization permits /tmp's macOS symlink but open/fstat and the
        // retained directory descriptor anchor all subsequent filesystem work.
        let canonical = directory.canonicalize()?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&canonical)?;
        let meta = file.metadata()?;
        match policy {
            DirectoryPolicy::Private => {
                if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o777 != 0o700 {
                    return Err(invalid("FIFO directory must be caller-owned mode 0700"));
                }
            }
            DirectoryPolicy::StockTemporary => {
                if canonical != Path::new("/tmp").canonicalize()?
                    || meta.uid() != 0
                    || meta.mode() & 0o1000 == 0
                {
                    return Err(invalid(
                        "stock FIFO root must be the root-owned sticky /tmp directory",
                    ));
                }
            }
        }
        let mut pair = Self {
            directory: file,
            server_lease: None,
            input: None,
            output: None,
            incoming_events: events,
            decoder: Decoder::default(),
            partial_since: None,
            quarantined: false,
            committed: false,
        };
        if adopt_native && events == CONTROL_INPUT {
            pair.server_lease = Some(pair.acquire_server_lease()?);
        }
        pair.input = Some(pair.make_pipe(input, adopt_native)?);
        // A failed bind removes only newly created inodes. Adopted native
        // descriptors and bytes remain available to the waiting client.
        pair.output = Some(pair.make_pipe(output, adopt_native)?);
        if adopt_native {
            // Replies from an earlier server cannot be attributed to a new
            // request. Do not drain them or silently discard a client's data.
            // macOS FIONREAD reports zero on an O_RDWR FIFO even when a
            // separate read descriptor sees bytes. POLLIN observes that case
            // without consuming or rewriting the pending reply.
            let mut pending = libc::pollfd {
                fd: pair
                    .output
                    .as_ref()
                    .expect("opened output")
                    .file
                    .as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut pending, 1, 0) } < 0 {
                return Err(io::Error::last_os_error());
            }
            if pending.revents != 0 {
                return Err(corrupt(
                    "preexisting FIFO output contains an unattributed reply",
                ));
            }
            for pipe in [&mut pair.input, &mut pair.output].into_iter().flatten() {
                if pipe.original_mode.is_some() {
                    if unsafe { libc::fchmod(pipe.file.as_raw_fd(), 0o600) } != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    pipe.mode_restricted = true;
                }
            }
        }
        pair.require_owned_names()?;
        pair.committed = true;
        Ok(pair)
    }

    fn acquire_server_lease(&self) -> io::Result<ServerLease> {
        // Never unlink this regular lock file: replacing a locked inode could
        // admit a second server. Native clients do not use this server lock.
        let name = CString::new(format!("AntelopeControl-AFX2DAW-{}.lock", unsafe {
            libc::geteuid()
        }))
        .expect("numeric uid");
        match stat_at(self.directory.as_raw_fd(), &name) {
            Ok(s) if !server_lease_valid(&s) => {
                return Err(corrupt(
                    "stock server lock has unexpected ownership, type or mode",
                ));
            }
            Ok(_) => {}
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {}
            Err(e) => return Err(e),
        }
        let fd = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDWR
                    | libc::O_CREAT
                    | libc::O_NONBLOCK
                    | libc::O_NOFOLLOW
                    | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let s = stat_file(&file)?;
        if !server_lease_valid(&s) {
            return Err(corrupt(
                "stock server lock has unexpected ownership, type or mode",
            ));
        }
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "stock AFX2DAW control endpoint already has a server",
            ));
        }
        let named = stat_at(self.directory.as_raw_fd(), &name)?;
        if !server_lease_valid(&named) || named.st_dev != s.st_dev || named.st_ino != s.st_ino {
            return Err(corrupt("stock server lock changed during open"));
        }
        Ok(ServerLease {
            name,
            identity: Identity {
                device: s.st_dev,
                inode: s.st_ino,
            },
            _file: file,
        })
    }

    fn make_pipe(&self, name: &str, adopt_native: bool) -> io::Result<OwnedPipe> {
        if name.is_empty()
            || name.len() > 128
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(invalid("invalid stock FIFO basename"));
        }
        let name = CString::new(name).map_err(|_| invalid("invalid FIFO name"))?;
        let fd = self.directory.as_raw_fd();
        let made = unsafe { libc::mkfifoat(fd, name.as_ptr(), 0o600) } == 0;
        if !made {
            let error = io::Error::last_os_error();
            if !adopt_native || error.raw_os_error() != Some(libc::EEXIST) {
                return Err(error);
            }
        }
        let created = stat_at(fd, &name)?;
        let identity = Identity {
            device: created.st_dev,
            inode: created.st_ino,
        };
        let expected_mode = if made { 0o600 } else { 0o666 };
        if !fifo_valid_mode(&created, expected_mode) {
            if made {
                remove_if_owned(fd, &name, identity);
            }
            return Err(corrupt("new FIFO has unexpected ownership or mode"));
        }
        let opened = unsafe {
            libc::openat(
                fd,
                name.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if opened < 0 {
            let error = io::Error::last_os_error();
            if made {
                remove_if_owned(fd, &name, identity);
            }
            return Err(error);
        }
        let file = unsafe { File::from_raw_fd(opened) };
        let metadata = match stat_file(&file) {
            Ok(m) => m,
            Err(error) => {
                if made {
                    remove_if_owned(fd, &name, identity);
                }
                return Err(error);
            }
        };
        if metadata.st_dev != identity.device
            || metadata.st_ino != identity.inode
            || !fifo_valid_mode(&metadata, expected_mode)
        {
            if made {
                remove_if_owned(fd, &name, identity);
            }
            return Err(corrupt("FIFO changed during open"));
        }
        Ok(OwnedPipe {
            name,
            identity,
            file,
            created: made,
            original_mode: (!made).then_some(0o666),
            mode_restricted: false,
        })
    }

    pub fn quarantined(&self) -> bool {
        self.quarantined || self.decoder.poisoned
    }

    /// Native-created descriptors retained in place during successful binding.
    pub fn adopted_pipe_count(&self) -> usize {
        [&self.input, &self.output]
            .into_iter()
            .flatten()
            .filter(|pipe| pipe.original_mode.is_some())
            .count()
    }

    fn require_owned_names(&mut self) -> io::Result<()> {
        if self.quarantined() {
            return Err(corrupt("FIFO endpoint is quarantined"));
        }
        let owned = [&self.input, &self.output]
            .into_iter()
            .flatten()
            .all(|pipe| {
                stat_at(self.directory.as_raw_fd(), &pipe.name).is_ok_and(|s| {
                    fifo_valid(&s)
                        && s.st_dev == pipe.identity.device
                        && s.st_ino == pipe.identity.inode
                })
            });
        let leased = self.server_lease.as_ref().is_none_or(|lease| {
            stat_at(self.directory.as_raw_fd(), &lease.name).is_ok_and(|s| {
                server_lease_valid(&s)
                    && s.st_dev == lease.identity.device
                    && s.st_ino == lease.identity.inode
            })
        });
        if !owned || !leased {
            self.quarantined = true;
            return Err(corrupt("FIFO path changed while endpoint was active"));
        }
        Ok(())
    }

    /// Return one complete stock frame, preserving coalesced following frames.
    /// None means the absolute deadline elapsed without any incomplete bytes.
    pub fn receive(&mut self, deadline: Instant) -> io::Result<Option<Vec<u8>>> {
        self.receive_inner(deadline, None)
    }
    /// Nonblocking service-loop receive. Fragmented bodies keep their original
    /// deadline across polls; an empty idle poll never quarantines the endpoint.
    pub fn poll_receive(
        &mut self,
        now: Instant,
        incomplete_timeout: std::time::Duration,
    ) -> io::Result<Option<Vec<u8>>> {
        self.require_owned_names()?;
        if self.quarantined() {
            return Err(corrupt("FIFO endpoint is quarantined"));
        }
        if incomplete_timeout.is_zero() {
            return Err(invalid("incomplete message timeout must be positive"));
        }
        if let Some(frame) = self
            .decoder
            .next(self.incoming_events)
            .inspect_err(|_| self.quarantined = true)?
        {
            self.partial_since = if self.decoder.buffered.is_empty() {
                None
            } else {
                Some(now)
            };
            return Ok(Some(frame));
        }
        if self.partial_since.is_none() && !self.decoder.buffered.is_empty() {
            self.partial_since = Some(now);
        }
        if self
            .partial_since
            .is_some_and(|at| now.saturating_duration_since(at) >= incomplete_timeout)
        {
            self.quarantined = true;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "incomplete FIFO message timed out",
            ));
        }
        loop {
            match self.decoder.next(self.incoming_events) {
                Ok(Some(frame)) => {
                    self.partial_since = if self.decoder.buffered.is_empty() {
                        None
                    } else {
                        Some(now)
                    };
                    return Ok(Some(frame));
                }
                Ok(None) => {}
                Err(e) => {
                    self.quarantined = true;
                    return Err(e);
                }
            }
            let mut bytes = [0; CHUNK_BYTES];
            match self
                .input
                .as_mut()
                .expect("created input")
                .file
                .read(&mut bytes)
            {
                Ok(0) => {
                    self.quarantined = true;
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "FIFO endpoint closed",
                    ));
                }
                Ok(n) => {
                    self.partial_since.get_or_insert(now);
                    self.decoder
                        .push(&bytes[..n])
                        .inspect_err(|_| self.quarantined = true)?;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(None),
                Err(e) => {
                    self.quarantined = true;
                    return Err(e);
                }
            }
        }
    }

    pub fn receive_interruptible(
        &mut self,
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> io::Result<Option<Vec<u8>>> {
        self.receive_inner(deadline, Some(cancelled))
    }

    fn receive_inner(
        &mut self,
        deadline: Instant,
        cancelled: Option<&AtomicBool>,
    ) -> io::Result<Option<Vec<u8>>> {
        if self.quarantined() {
            return Err(corrupt("FIFO endpoint is quarantined"));
        }
        loop {
            self.require_owned_names()?;
            check_cancelled(cancelled).inspect_err(|_| self.quarantined = true)?;
            if let Some(frame) = self.decoder.next(self.incoming_events)? {
                return Ok(Some(frame));
            }
            let ready = match wait(
                self.input.as_ref().expect("created input").file.as_raw_fd(),
                libc::POLLIN,
                deadline,
                cancelled,
            ) {
                Ok(value) => value,
                Err(error) => {
                    self.quarantined = true;
                    return Err(error);
                }
            };
            if !ready {
                return self.decoder.timeout();
            }
            let mut bytes = [0u8; CHUNK_BYTES];
            match self
                .input
                .as_mut()
                .expect("created input")
                .file
                .read(&mut bytes)
            {
                Ok(0) => {
                    self.quarantined = true;
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "FIFO unexpectedly closed",
                    ));
                }
                Ok(n) => self.decoder.push(&bytes[..n])?,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => {
                    self.quarantined = true;
                    return Err(error);
                }
            }
        }
    }

    /// A partial or failed write quarantines this endpoint. The caller must not
    /// retry an ambiguous allocation/settings/release reply on the shared bus.
    pub fn send_reply(&mut self, payload: &[u8], deadline: Instant) -> io::Result<()> {
        self.send_event_inner(Event::Control, payload, deadline, None)
    }

    pub fn send_reply_interruptible(
        &mut self,
        payload: &[u8],
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> io::Result<()> {
        self.send_event_inner(Event::Control, payload, deadline, Some(cancelled))
    }

    pub fn send_event(
        &mut self,
        event: Event,
        payload: &[u8],
        deadline: Instant,
    ) -> io::Result<()> {
        self.send_event_inner(event, payload, deadline, None)
    }

    pub fn send_event_interruptible(
        &mut self,
        event: Event,
        payload: &[u8],
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> io::Result<()> {
        self.send_event_inner(event, payload, deadline, Some(cancelled))
    }

    fn send_event_inner(
        &mut self,
        event: Event,
        payload: &[u8],
        deadline: Instant,
        cancelled: Option<&AtomicBool>,
    ) -> io::Result<()> {
        self.require_owned_names()?;
        if self.quarantined() {
            return Err(corrupt("FIFO endpoint is quarantined"));
        }
        if self.incoming_events == CONTROL_INPUT && event != Event::Control {
            return Err(invalid("control endpoint replies must use event 4"));
        }
        if payload.len() > MAX_REPLY_BYTES {
            return Err(invalid("FIFO reply exceeds 256 KiB"));
        }
        let mut frame = Vec::with_capacity(HEADER_BYTES + payload.len());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.push(event as u8);
        frame.extend_from_slice(payload);
        let result = self.send_frame(&frame, deadline, cancelled);
        if result.is_err() {
            self.quarantined = true;
        }
        result
    }

    fn send_frame(
        &mut self,
        frame: &[u8],
        deadline: Instant,
        cancelled: Option<&AtomicBool>,
    ) -> io::Result<()> {
        let file = &mut self.output.as_mut().expect("created output").file;
        let mut at = 0;
        while at < frame.len() {
            if !wait(file.as_raw_fd(), libc::POLLOUT, deadline, cancelled)? {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "FIFO reply deadline elapsed",
                ));
            }
            match file.write(&frame[at..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "FIFO reply made no progress",
                    ))
                }
                Ok(n) => at += n,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

impl Drop for FifoPair {
    fn drop(&mut self) {
        for pipe in [&self.input, &self.output].into_iter().flatten() {
            if self.committed || pipe.created {
                remove_if_owned(self.directory.as_raw_fd(), &pipe.name, pipe.identity);
            } else if let Some(mode) = pipe.original_mode.filter(|_| pipe.mode_restricted) {
                // A failed adoption has no right to remove a client's names.
                // Restore a mode changed during a partially completed bind.
                if stat_file(&pipe.file).is_ok_and(|s| {
                    s.st_nlink == 1
                        && s.st_dev == pipe.identity.device
                        && s.st_ino == pipe.identity.inode
                        && s.st_uid == unsafe { libc::geteuid() }
                }) {
                    unsafe {
                        libc::fchmod(pipe.file.as_raw_fd(), mode);
                    }
                }
            }
        }
    }
}

fn fifo_valid(s: &libc::stat) -> bool {
    fifo_valid_mode(s, 0o600)
}

fn fifo_valid_mode(s: &libc::stat, mode: libc::mode_t) -> bool {
    s.st_mode & libc::S_IFMT == libc::S_IFIFO
        && s.st_uid == unsafe { libc::geteuid() }
        && s.st_mode & 0o7777 == mode
        && s.st_nlink == 1
}

fn server_lease_valid(s: &libc::stat) -> bool {
    s.st_mode & libc::S_IFMT == libc::S_IFREG
        && s.st_uid == unsafe { libc::geteuid() }
        && s.st_mode & 0o7777 == 0o600
        && s.st_nlink == 1
}

fn stat_at(directory: libc::c_int, name: &CString) -> io::Result<libc::stat> {
    let mut result = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe {
        libc::fstatat(
            directory,
            name.as_ptr(),
            result.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { result.assume_init() })
}

fn stat_file(file: &File) -> io::Result<libc::stat> {
    let mut result = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(file.as_raw_fd(), result.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { result.assume_init() })
}

fn remove_if_owned(directory: libc::c_int, name: &CString, expected: Identity) {
    if let Ok(s) = stat_at(directory, name) {
        if s.st_mode & libc::S_IFMT == libc::S_IFIFO
            && s.st_uid == unsafe { libc::geteuid() }
            && s.st_nlink == 1
            && s.st_dev == expected.device
            && s.st_ino == expected.inode
        {
            unsafe {
                libc::unlinkat(directory, name.as_ptr(), 0);
            }
        }
    }
}

fn check_cancelled(cancelled: Option<&AtomicBool>) -> io::Result<()> {
    if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "FIFO endpoint cancelled",
        ));
    }
    Ok(())
}

fn wait(
    fd: libc::c_int,
    event: libc::c_short,
    deadline: Instant,
    cancelled: Option<&AtomicBool>,
) -> io::Result<bool> {
    loop {
        check_cancelled(cancelled)?;
        let now = Instant::now();
        if now >= deadline {
            return Ok(false);
        }
        let remaining = deadline.duration_since(now);
        let mut milliseconds = remaining
            .as_millis()
            .saturating_add(u128::from(
                !remaining.subsec_nanos().is_multiple_of(1_000_000),
            ))
            .min(libc::c_int::MAX as u128) as libc::c_int;
        if cancelled.is_some() {
            milliseconds = milliseconds.min(50);
        }
        let mut p = libc::pollfd {
            fd,
            events: event,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut p, 1, milliseconds) };
        if result == 0 {
            continue;
        }
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if p.revents & (libc::POLLERR | libc::POLLNVAL | libc::POLLHUP) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "FIFO poll reported a closed or invalid endpoint",
            ));
        }
        if p.revents & event != 0 {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, DirBuilder};
    use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::Duration;

    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "ac-afx-fifo-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
        fn pair(&self) -> FifoPair {
            FifoPair::control(&self.0, DirectoryPolicy::Private).unwrap()
        }
        fn client(&self, name: &str) -> File {
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(self.0.join(name))
                .unwrap()
        }
        fn native_pipe(&self, name: &str) -> File {
            let path = self.0.join(name);
            let c = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o666) }, 0);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
            self.client(name)
        }
        fn adopt(&self) -> io::Result<FifoPair> {
            // The only production adoption path checks canonical /tmp. These
            // tests exercise identical binding logic in an isolated0700 root.
            FifoPair::create(
                &self.0,
                DirectoryPolicy::Private,
                "ANTELOPE_CONTROL_PIPE_IN",
                "ANTELOPE_CONTROL_PIPE_OUT",
                CONTROL_INPUT,
                true,
            )
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(2)
    }
    fn frame(text: &str) -> Vec<u8> {
        wire::encode_control_reply(text.as_bytes()).unwrap()
    }
    use crate::afx2daw::wire;

    #[test]
    fn native_client_first_preserves_open_descriptors_queued_request_and_exact_reply() {
        let temp = Temp::new();
        let mut input = temp.native_pipe("ANTELOPE_CONTROL_PIPE_IN");
        let mut output = temp.native_pipe("ANTELOPE_CONTROL_PIPE_OUT");
        let old = input.metadata().unwrap().ino();
        input.write_all(&frame("ping")).unwrap();
        let mut server = temp.adopt().unwrap();
        assert_eq!(
            fs::metadata(temp.0.join("ANTELOPE_CONTROL_PIPE_IN"))
                .unwrap()
                .ino(),
            old
        );
        for pipe in [&input, &output] {
            assert_eq!(pipe.metadata().unwrap().mode() & 0o777, 0o600);
        }
        assert_eq!(server.receive(deadline()).unwrap().unwrap(), frame("ping"));
        server.send_reply(&[1], deadline()).unwrap();
        let mut response = [0; 6];
        output.read_exact(&mut response).unwrap();
        assert_eq!(response, [1, 0, 0, 0, 4, 1]);
        assert_eq!(temp.adopt().err().unwrap().kind(), io::ErrorKind::AddrInUse);
        drop(server);
        assert!(!temp.0.join("ANTELOPE_CONTROL_PIPE_IN").exists());
        assert!(!temp.0.join("ANTELOPE_CONTROL_PIPE_OUT").exists());
        // Reuse the stable unlocked lease inode after the server exits.
        let lease = fs::read_dir(&temp.0)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let ino = fs::metadata(&lease).unwrap().ino();
        drop(temp.adopt().unwrap());
        assert_eq!(fs::metadata(lease).unwrap().ino(), ino);
    }

    #[test]
    fn incomplete_native_pair_is_completed_in_either_creation_order() {
        for existing in ["ANTELOPE_CONTROL_PIPE_IN", "ANTELOPE_CONTROL_PIPE_OUT"] {
            let temp = Temp::new();
            let pipe = temp.native_pipe(existing);
            let ino = pipe.metadata().unwrap().ino();
            let server = temp.adopt().unwrap();
            assert_eq!(fs::metadata(temp.0.join(existing)).unwrap().ino(), ino);
            drop(server);
            assert!(!temp.0.join(existing).exists());
        }
    }

    #[test]
    fn stale_server_pipes_and_nonstock_modes_are_never_adopted() {
        for mode in [0o600, 0o400, 0o644, 0o660, 0o777] {
            let temp = Temp::new();
            let p = temp.native_pipe("ANTELOPE_CONTROL_PIPE_IN");
            fs::set_permissions(
                temp.0.join("ANTELOPE_CONTROL_PIPE_IN"),
                fs::Permissions::from_mode(mode),
            )
            .unwrap();
            let before = p.metadata().unwrap().ino();
            assert!(
                temp.adopt().is_err(),
                "accepted mode {mode:o}; actual {:o}",
                p.metadata().unwrap().mode()
            );
            let after = fs::metadata(temp.0.join("ANTELOPE_CONTROL_PIPE_IN")).unwrap();
            assert_eq!(after.ino(), before);
            assert_eq!(after.mode() & 0o7777, mode);
            assert!(!temp.0.join("ANTELOPE_CONTROL_PIPE_OUT").exists());
        }
    }

    #[test]
    fn failed_adoption_preserves_client_names_modes_and_queued_bytes() {
        for input_exists in [false, true] {
            let temp = Temp::new();
            let mut input = input_exists.then(|| temp.native_pipe("ANTELOPE_CONTROL_PIPE_IN"));
            let mut output = temp.native_pipe("ANTELOPE_CONTROL_PIPE_OUT");
            if let Some(input) = &mut input {
                input.write_all(&frame("ping")).unwrap();
            }
            output.write_all(&frame("old reply")).unwrap();
            assert!(temp
                .adopt()
                .err()
                .unwrap()
                .to_string()
                .contains("unattributed"));
            assert_eq!(output.metadata().unwrap().mode() & 0o777, 0o666);
            let mut old_reply = vec![0; frame("old reply").len()];
            output.read_exact(&mut old_reply).unwrap();
            assert_eq!(old_reply, frame("old reply"));
            if let Some(mut input) = input {
                assert_eq!(input.metadata().unwrap().mode() & 0o777, 0o666);
                let mut queued = vec![0; frame("ping").len()];
                input.read_exact(&mut queued).unwrap();
                assert_eq!(queued, frame("ping"));
            } else {
                assert!(!temp.0.join("ANTELOPE_CONTROL_PIPE_IN").exists());
            }
        }
    }

    #[test]
    fn native_adoption_refuses_links_and_rolls_back_only_new_names() {
        for kind in ["regular", "symlink", "hardlink"] {
            let temp = Temp::new();
            let p = temp.native_pipe("ANTELOPE_CONTROL_PIPE_IN");
            let out = temp.0.join("ANTELOPE_CONTROL_PIPE_OUT");
            match kind {
                "regular" => fs::write(&out, b"preserve").unwrap(),
                "symlink" => symlink(temp.0.join("ANTELOPE_CONTROL_PIPE_IN"), &out).unwrap(),
                _ => fs::hard_link(temp.0.join("ANTELOPE_CONTROL_PIPE_IN"), &out).unwrap(),
            }
            assert!(temp.adopt().is_err());
            assert!(fs::symlink_metadata(&out).is_ok());
            assert_eq!(p.metadata().unwrap().mode() & 0o777, 0o666);
        }
    }

    #[test]
    fn private_fixture_never_adopts_native_client_pipes() {
        let temp = Temp::new();
        let p = temp.native_pipe("ANTELOPE_CONTROL_PIPE_IN");
        assert!(FifoPair::control(&temp.0, DirectoryPolicy::Private).is_err());
        assert_eq!(p.metadata().unwrap().mode() & 0o777, 0o666);
    }

    #[test]
    fn replaced_server_lease_quarantines_before_receiving_a_queued_request() {
        let temp = Temp::new();
        let mut server = temp.adopt().unwrap();
        let mut input = temp.client("ANTELOPE_CONTROL_PIPE_IN");
        input.write_all(&frame("ping")).unwrap();
        let lock = temp
            .0
            .join(server.server_lease.as_ref().unwrap().name.to_str().unwrap());
        fs::remove_file(&lock).unwrap();
        fs::write(&lock, b"retain replacement").unwrap();
        assert!(server.receive(deadline()).is_err());
        assert!(server.quarantined());
        drop(server);
        assert_eq!(fs::read(&lock).unwrap(), b"retain replacement");
    }

    #[test]
    fn unsafe_server_lock_objects_are_preserved_without_opening_pipes() {
        for kind in ["permissions", "symlink", "fifo", "hardlink"] {
            let temp = Temp::new();
            let lock = temp
                .0
                .join(format!("AntelopeControl-AFX2DAW-{}.lock", unsafe {
                    libc::geteuid()
                }));
            match kind {
                "permissions" => fs::write(&lock, b"retain").unwrap(),
                "symlink" => symlink(temp.0.join("target"), &lock).unwrap(),
                "fifo" => {
                    let name = CString::new(lock.as_os_str().as_encoded_bytes()).unwrap();
                    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
                }
                _ => {
                    fs::write(&lock, b"retain").unwrap();
                    fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
                    fs::hard_link(&lock, temp.0.join("other")).unwrap();
                }
            }
            assert!(temp.adopt().is_err());
            assert!(fs::symlink_metadata(&lock).is_ok());
            assert!(!temp.0.join("ANTELOPE_CONTROL_PIPE_IN").exists());
            assert!(!temp.0.join("ANTELOPE_CONTROL_PIPE_OUT").exists());
        }
    }

    #[test]
    fn every_header_and_body_split_preserves_two_coalesced_frames() {
        let bytes = [frame("ping"), frame("get_split_info")].concat();
        for split in 0..=bytes.len() {
            let mut d = Decoder::default();
            d.push(&bytes[..split]).unwrap();
            let first = d.next(&[CONTROL_EVENT]).unwrap();
            d.push(&bytes[split..]).unwrap();
            let first = first.or_else(|| d.next(&[CONTROL_EVENT]).unwrap()).unwrap();
            assert_eq!(first, frame("ping"));
            assert_eq!(
                d.next(&[CONTROL_EVENT]).unwrap().unwrap(),
                frame("get_split_info")
            );
            assert!(d.next(&[CONTROL_EVENT]).unwrap().is_none());
        }
    }

    #[test]
    fn oversized_wrong_event_and_partial_timeout_never_resynchronize() {
        for bytes in [vec![0xff, 0xff, 0xff, 0xff, 4], vec![0, 0, 0, 0, 64]] {
            let mut d = Decoder::default();
            d.push(&bytes).unwrap();
            assert!(d.next(&[4]).is_err());
            assert!(d.poisoned);
            assert!(d.push(&frame("ping")).is_err());
        }
        for n in 1..frame("ping").len() {
            let mut d = Decoder::default();
            d.push(&frame("ping")[..n]).unwrap();
            assert!(d.next(&[4]).unwrap().is_none());
            assert_eq!(d.timeout().unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert!(d.poisoned);
        }
        let mut d = Decoder::default();
        assert!(d.timeout().unwrap().is_none());
        assert!(!d.poisoned);
    }

    #[test]
    fn maximum_request_and_buffer_overflow_are_bounded() {
        let mut bytes = (MAX_PAYLOAD_BYTES as u32).to_le_bytes().to_vec();
        bytes.push(4);
        bytes.resize(HEADER_BYTES + MAX_PAYLOAD_BYTES, 0);
        let mut d = Decoder::default();
        for chunk in bytes.chunks(CHUNK_BYTES) {
            d.push(chunk).unwrap();
        }
        assert_eq!(d.next(&[4]).unwrap().unwrap(), bytes);
        assert!(d.push(&vec![0; CHUNK_BYTES + 1]).is_err());
        assert!(d.poisoned);
    }

    #[test]
    fn real_fifo_roundtrip_and_idle_timeout_keep_exact_stock_bytes() {
        let temp = Temp::new();
        let mut p = temp.pair();
        let mut input = temp.client("ANTELOPE_CONTROL_PIPE_IN");
        let mut output = temp.client("ANTELOPE_CONTROL_PIPE_OUT");
        assert!(p
            .receive(Instant::now() + Duration::from_millis(5))
            .unwrap()
            .is_none());
        assert!(!p.quarantined());
        input
            .write_all(&[frame("ping"), frame("close")].concat())
            .unwrap();
        assert_eq!(p.receive(deadline()).unwrap().unwrap(), frame("ping"));
        assert_eq!(p.receive(deadline()).unwrap().unwrap(), frame("close"));
        p.send_reply(&[1], deadline()).unwrap();
        let mut observed = [0; 6];
        output.read_exact(&mut observed).unwrap();
        assert_eq!(observed, [1, 0, 0, 0, 4, 1]);
        drop(p);
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 0);
    }

    #[test]
    fn large_metadata_reply_supports_real_partial_writes_with_one_deadline() {
        let temp = Temp::new();
        let mut p = temp.pair();
        let mut output = temp.client("ANTELOPE_CONTROL_PIPE_OUT");
        let payload = vec![b'x'; MAX_REPLY_BYTES];
        let size = HEADER_BYTES + payload.len();
        let reader = thread::spawn(move || {
            let until = deadline();
            let mut got = Vec::new();
            let mut buf = [0u8; 997];
            while got.len() < size {
                assert!(wait(output.as_raw_fd(), libc::POLLIN, until, None).unwrap());
                match output.read(&mut buf) {
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    other => panic!("{other:?}"),
                }
            }
            got
        });
        p.send_reply(&payload, deadline()).unwrap();
        let got = reader.join().unwrap();
        assert_eq!(&got[..5], &[0, 0, 4, 0, 4]);
        assert_eq!(&got[5..], payload);
    }

    #[test]
    fn stalled_output_quarantines_without_retry_and_oversize_refuses_before_write() {
        let temp = Temp::new();
        let mut p = temp.pair();
        assert_eq!(
            p.send_reply(&vec![0; MAX_REPLY_BYTES + 1], deadline())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(!p.quarantined());
        let start = Instant::now();
        assert_eq!(
            p.send_reply(&vec![0; MAX_REPLY_BYTES], start + Duration::from_millis(20))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(p.quarantined());
        assert!(p.send_reply(&[1], deadline()).is_err());
    }

    #[test]
    fn fragmented_input_timeout_quarantines_late_bytes() {
        let temp = Temp::new();
        let mut p = temp.pair();
        let mut input = temp.client("ANTELOPE_CONTROL_PIPE_IN");
        input.write_all(&frame("ping")[..3]).unwrap();
        assert_eq!(
            p.receive(Instant::now() + Duration::from_millis(10))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        input.write_all(&frame("ping")[3..]).unwrap();
        assert!(p.receive(deadline()).is_err());
    }

    #[test]
    fn existing_output_rolls_back_input_without_overwriting_foreign_names() {
        for symlinked in [false, true] {
            let temp = Temp::new();
            let target = temp.0.join("foreign");
            fs::write(&target, b"retain").unwrap();
            let name = temp.0.join("ANTELOPE_CONTROL_PIPE_OUT");
            if symlinked {
                symlink(&target, &name).unwrap();
            } else {
                fs::write(&name, b"retain").unwrap();
            }
            assert!(FifoPair::control(&temp.0, DirectoryPolicy::Private).is_err());
            assert!(!temp.0.join("ANTELOPE_CONTROL_PIPE_IN").exists());
            assert_eq!(fs::read(&target).unwrap(), b"retain");
            assert_eq!(fs::read(&name).unwrap(), b"retain");
        }
    }

    #[test]
    fn drop_preserves_a_replaced_inode_and_still_removes_its_other_pipe() {
        let temp = Temp::new();
        let p = temp.pair();
        let name = temp.0.join("ANTELOPE_CONTROL_PIPE_IN");
        fs::remove_file(&name).unwrap();
        fs::write(&name, b"replacement").unwrap();
        drop(p);
        assert_eq!(fs::read(&name).unwrap(), b"replacement");
        assert!(!temp.0.join("ANTELOPE_CONTROL_PIPE_OUT").exists());
    }

    #[test]
    fn replaced_paths_quarantine_before_buffered_receive_poll_or_reply() {
        for operation in 0..3 {
            let temp = Temp::new();
            let mut p = temp.pair();
            p.decoder.push(&frame("ping")).unwrap();
            let path = temp.0.join("ANTELOPE_CONTROL_PIPE_IN");
            fs::remove_file(&path).unwrap();
            fs::write(&path, b"replacement").unwrap();
            let error = match operation {
                0 => p.receive(deadline()).unwrap_err(),
                1 => p
                    .poll_receive(Instant::now(), Duration::from_secs(1))
                    .unwrap_err(),
                _ => p.send_reply(&[1], deadline()).unwrap_err(),
            };
            assert!(error.to_string().contains("path changed"));
            assert!(p.quarantined());
            drop(p);
            assert_eq!(fs::read(path).unwrap(), b"replacement");
            assert!(!temp.0.join("ANTELOPE_CONTROL_PIPE_OUT").exists());
        }
    }

    #[test]
    fn directory_descriptor_anchors_cleanup_after_directory_rename() {
        let temp = Temp::new();
        let p = temp.pair();
        let moved = temp.0.with_extension("moved");
        fs::rename(&temp.0, &moved).unwrap();
        DirBuilder::new().mode(0o700).create(&temp.0).unwrap();
        fs::write(
            temp.0.join("ANTELOPE_CONTROL_PIPE_IN"),
            b"replacement directory",
        )
        .unwrap();
        drop(p);
        assert_eq!(fs::read_dir(&moved).unwrap().count(), 0);
        fs::remove_dir(&moved).unwrap();
        assert_eq!(
            fs::read(temp.0.join("ANTELOPE_CONTROL_PIPE_IN")).unwrap(),
            b"replacement directory"
        );
    }

    #[test]
    fn unsafe_directory_and_wrong_stock_root_refuse_before_pipe_creation() {
        let temp = Temp::new();
        fs::set_permissions(&temp.0, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(FifoPair::control(&temp.0, DirectoryPolicy::Private).is_err());
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 0);
        assert!(FifoPair::control(&temp.0, DirectoryPolicy::StockTemporary).is_err());
    }

    #[test]
    fn dedicated_tunnel_is_event_64_with_control_event_reply() {
        let temp = Temp::new();
        for master in [0, 3, 36, 255] {
            assert!(FifoPair::tunnel(&temp.0, DirectoryPolicy::Private, master).is_err());
        }
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 0);
        let mut p = FifoPair::tunnel(&temp.0, DirectoryPolicy::Private, 4).unwrap();
        let mut input = temp.client("ANTELOPE_EVENT_IN_PIPE4");
        let payload = br#"{"command":"ping"}"#;
        let mut request = (payload.len() as u32).to_le_bytes().to_vec();
        request.push(64);
        request.extend_from_slice(payload);
        input.write_all(&request).unwrap();
        let received = p.receive(deadline()).unwrap().unwrap();
        wire::decode_tunnel_ping_frame(&received).unwrap();
        p.send_reply(&[1], deadline()).unwrap();
        let mut output = temp.client("ANTELOPE_EVENT_OUT_PIPE4");
        let mut bytes = [0; 6];
        output.read_exact(&mut bytes).unwrap();
        assert_eq!(bytes, [1, 0, 0, 0, 4, 1]);
    }

    #[test]
    fn cancellation_interrupts_idle_input_and_backpressured_reply() {
        use std::sync::Arc;
        for sending in [false, true] {
            let temp = Temp::new();
            let mut p = temp.pair();
            let flag = Arc::new(AtomicBool::new(false));
            let other = flag.clone();
            let stop = thread::spawn(move || {
                thread::sleep(Duration::from_millis(10));
                other.store(true, Ordering::Release);
            });
            let start = Instant::now();
            let result = if sending {
                p.send_reply_interruptible(&vec![0; MAX_REPLY_BYTES], deadline(), &flag)
                    .map(|_| None)
            } else {
                p.receive_interruptible(deadline(), &flag)
            };
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
            assert!(start.elapsed() < Duration::from_secs(1));
            assert!(p.quarantined());
            stop.join().unwrap();
        }
    }

    #[test]
    fn all_stock_outgoing_event_values_are_exact_and_control_endpoint_stays_control_only() {
        let temp = Temp::new();
        let mut tunnel = FifoPair::tunnel(&temp.0, DirectoryPolicy::Private, 4).unwrap();
        let mut client = temp.client("ANTELOPE_EVENT_OUT_PIPE4");
        for number in [1, 2, 4, 16, 32, 64] {
            let event = Event::try_from(number).unwrap();
            tunnel.send_event(event, b"payload", deadline()).unwrap();
            let mut bytes = [0; 12];
            client.read_exact(&mut bytes).unwrap();
            assert_eq!(bytes[..4], 7u32.to_le_bytes());
            assert_eq!(bytes[4], number);
            assert_eq!(&bytes[5..], b"payload");
        }
        for value in [0, 3, 8, 128, 255] {
            assert!(Event::try_from(value).is_err());
        }
        drop(tunnel);
        let mut control = temp.pair();
        assert_eq!(
            control
                .send_event(Event::Json, b"payload", deadline())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(!control.quarantined());
        control.send_reply(&[1], deadline()).unwrap();
    }
}

#[cfg(test)]
mod poll_tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    #[test]
    fn idle_polls_and_fragmentation_keep_the_original_incomplete_deadline() {
        let directory = std::env::temp_dir().join(format!(
            "ac-native-poll-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        {
            let mut pair = FifoPair::control(&directory, DirectoryPolicy::Private).unwrap();
            let mut input = OpenOptions::new()
                .write(true)
                .open(directory.join("ANTELOPE_CONTROL_PIPE_IN"))
                .unwrap();
            let now = Instant::now();
            assert!(pair
                .poll_receive(now, Duration::from_secs(1))
                .unwrap()
                .is_none());
            let frame = crate::afx2daw::wire::encode_control_reply(b"ping").unwrap();
            input.write_all(&frame[..2]).unwrap();
            assert!(pair
                .poll_receive(now, Duration::from_secs(1))
                .unwrap()
                .is_none());
            assert!(pair
                .poll_receive(now + Duration::from_millis(900), Duration::from_secs(1))
                .unwrap()
                .is_none());
            input.write_all(&frame[2..]).unwrap();
            assert_eq!(
                pair.poll_receive(now + Duration::from_millis(950), Duration::from_secs(1))
                    .unwrap(),
                Some(frame)
            );
            input.write_all(&[1]).unwrap();
            assert!(pair
                .poll_receive(now + Duration::from_secs(2), Duration::from_secs(1))
                .unwrap()
                .is_none());
            assert_eq!(
                pair.poll_receive(now + Duration::from_secs(3), Duration::from_secs(1))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::TimedOut
            );
            assert!(pair.quarantined());
        }
        fs::remove_dir(directory).unwrap();
    }
}
