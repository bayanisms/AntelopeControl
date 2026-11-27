//! Process-owned FIFO/image handles;
//! parent socket EOF drops those handles even after parent SIGKILL. No HID,
//! channel allocation, native GUI, renderer or global stock endpoint is opened.
//!
//! Parents retain connection-bound capabilities, never a second owning FIFO.
//! Killing this helper itself is a different, unresolved crash case.
use crate::{
    afx2daw_image::{ImageNames, ImagePublisher, IMAGE_MEMORY_BYTES},
    afx2daw_transport::{DirectoryPolicy, Event, FifoPair, MAX_REPLY_BYTES},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    net::Shutdown,
    os::{fd::AsRawFd, unix::fs::MetadataExt, unix::net::UnixStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const HEADER: usize = 16;
const VERSION: u8 = 1;
const POLL_BYTES: usize = 512 * 1024;
const MAX_REPLY: usize = POLL_BYTES * 2 + 16384;
const FRAME_BUDGET: Duration = Duration::from_secs(2);
pub const CONTROL: u8 = 1;
pub const TUNNEL: u8 = 2;
pub const IMAGE: u8 = 3;
pub const PUBLISH: u8 = 4;
pub const RELEASE: u8 = 5;
pub const STATUS: u8 = 6;
pub const STOP: u8 = 7;
pub const POLL: u8 = 8;
pub const REPLY: u8 = 9;
pub const EVENT: u8 = 10;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// A unique private session namespace, never the stock image names. Existing
/// objects are refused by the existing exclusive-creation primitives.
pub struct Scope {
    directory: PathBuf,
    namespace: String,
    directory_identity: (u64, u64),
    stock: bool,
}
impl Scope {
    pub fn private(directory: &Path, namespace: &str) -> io::Result<Self> {
        if !directory.is_absolute()
            || namespace.len() != 16
            || !namespace.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(invalid(
                "resource scope needs an absolute private directory and 16 hex digits",
            ));
        }
        let meta = std::fs::symlink_metadata(directory)?;
        if !meta.is_dir()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o777 != 0o700
        {
            return Err(invalid("resource directory must be caller-owned mode 0700"));
        }
        let canonical = directory.canonicalize()?;
        let current = std::fs::symlink_metadata(&canonical)?;
        if (current.dev(), current.ino()) != (meta.dev(), meta.ino()) {
            return Err(invalid("resource directory changed"));
        }
        Ok(Self {
            directory: canonical,
            namespace: namespace.into(),
            directory_identity: (meta.dev(), meta.ino()),
            stock: false,
        })
    }
    pub fn stock() -> io::Result<Self> {
        let directory = Path::new("/tmp").canonicalize()?;
        let meta = std::fs::symlink_metadata(&directory)?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o1000 == 0 {
            return Err(invalid(
                "stock resource root must be root-owned sticky /tmp",
            ));
        }
        Ok(Self {
            directory,
            namespace: String::new(),
            directory_identity: (meta.dev(), meta.ino()),
            stock: true,
        })
    }
    pub fn directory(&self) -> &Path {
        &self.directory
    }
    pub fn namespace(&self) -> &str {
        &self.namespace
    }
    pub fn is_stock(&self) -> bool {
        self.stock
    }
    pub(crate) fn identity(&self) -> (u64, u64) {
        self.directory_identity
    }
    fn policy(&self) -> DirectoryPolicy {
        if self.stock {
            DirectoryPolicy::StockTemporary
        } else {
            DirectoryPolicy::Private
        }
    }
    fn require_directory(&self) -> io::Result<()> {
        let meta = std::fs::symlink_metadata(&self.directory)?;
        if !meta.is_dir()
            || if self.stock {
                meta.uid() != 0 || meta.mode() & 0o1000 == 0
            } else {
                meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o777 != 0o700
            }
            || (meta.dev(), meta.ino()) != self.directory_identity
        {
            return Err(invalid("resource directory identity changed"));
        }
        Ok(())
    }
    pub fn image_names(&self, master: u8) -> io::Result<ImageNames> {
        if !(4..=35).contains(&master) {
            return Err(invalid("resource master must be4..35"));
        }
        if self.stock {
            return ImageNames::stock(master);
        }
        Ok(ImageNames {
            memory: format!("/acrm_{}_{master}", self.namespace),
            semaphore: format!("/acrs_{}_{master}", self.namespace),
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    pub id: u32,
    pub kind: String,
    pub master: Option<u8>,
    pub names: Vec<String>,
    #[serde(default)]
    pub adopted_pipes: usize,
}
enum Handle {
    Pair(FifoPair),
    Image(ImagePublisher),
}
struct Owned {
    info: Resource,
    handle: Handle,
}
struct Resources {
    scope: Scope,
    next: u32,
    objects: BTreeMap<u32, Owned>,
    cursor: u32,
}
// Keep the exclusive server lease until all old tunnels/images have retired.
// BTreeMap's key order is unrelated to this lifetime rule: control is normally
// the first allocated ID, so clearing the map directly releases it too early.
fn drop_control_last<T>(objects: &mut BTreeMap<u32, T>, is_control: impl Fn(&T) -> bool) {
    let mut controls = Vec::new();
    for object in std::mem::take(objects).into_values() {
        if is_control(&object) {
            controls.push(object);
        } else {
            drop(object);
        }
    }
    drop(controls);
}
impl Resources {
    fn clear(&mut self) {
        drop_control_last(&mut self.objects, |o| o.info.kind == "control");
    }
    fn create(&mut self, op: u8, body: &[u8]) -> io::Result<Resource> {
        self.scope.require_directory()?;
        if self.scope.stock
            && op != CONTROL
            && !self.objects.values().any(|o| o.info.kind == "control")
        {
            return Err(invalid(
                "stock resource creation requires the owned control-server lease",
            ));
        }
        let (kind, master) = match (op, body) {
            (CONTROL, []) => ("control", None),
            (TUNNEL, [m]) if (4..=35).contains(m) => ("tunnel", Some(*m)),
            (IMAGE, [m]) if (4..=35).contains(m) => ("image", Some(*m)),
            _ => return Err(invalid("invalid resource creation")),
        };
        if self.objects.len() >= 65
            || self
                .objects
                .values()
                .any(|o| o.info.kind == kind && o.info.master == master)
        {
            return Err(invalid(
                "resource scope already owned or capacity exhausted",
            ));
        }
        let id = self
            .next
            .checked_add(1)
            .ok_or_else(|| invalid("resource identity exhausted"))?;
        let (handle, names) = match op {
            CONTROL => (
                Handle::Pair(FifoPair::control(
                    &self.scope.directory,
                    self.scope.policy(),
                )?),
                vec![
                    "ANTELOPE_CONTROL_PIPE_IN".into(),
                    "ANTELOPE_CONTROL_PIPE_OUT".into(),
                ],
            ),
            TUNNEL => {
                let m = master.expect("validated master");
                (
                    Handle::Pair(FifoPair::tunnel(
                        &self.scope.directory,
                        self.scope.policy(),
                        m,
                    )?),
                    vec![
                        format!("ANTELOPE_EVENT_IN_PIPE{m}"),
                        format!("ANTELOPE_EVENT_OUT_PIPE{m}"),
                    ],
                )
            }
            IMAGE => {
                let names = self.scope.image_names(master.expect("validated master"))?;
                (
                    Handle::Image(ImagePublisher::create(&names)?),
                    vec![names.memory, names.semaphore],
                )
            }
            _ => unreachable!(),
        };
        let adopted_pipes = match &handle {
            Handle::Pair(p) => p.adopted_pipe_count(),
            _ => 0,
        };
        let info = Resource {
            id,
            kind: kind.into(),
            master,
            names,
            adopted_pipes,
        };
        self.objects.insert(
            id,
            Owned {
                info: info.clone(),
                handle,
            },
        );
        self.next = id;
        Ok(info)
    }
    fn command(&mut self, op: u8, id: u32, body: &[u8]) -> io::Result<Value> {
        match op {
            CONTROL | TUNNEL | IMAGE if id == 0 => Ok(json!({"resource":self.create(op,body)?})),
            PUBLISH => {
                let Some(Owned {
                    handle: Handle::Image(image),
                    ..
                }) = self.objects.get_mut(&id)
                else {
                    return Err(invalid("image resource no longer owned"));
                };
                image.publish(body)?;
                Ok(json!({"published":true}))
            }
            RELEASE if body.is_empty() => {
                if self
                    .objects
                    .get(&id)
                    .is_some_and(|o| o.info.kind == "control")
                    && self.objects.len() > 1
                {
                    return Err(invalid(
                        "release tunnel and image resources before the control-server lease",
                    ));
                }
                let owned = self
                    .objects
                    .remove(&id)
                    .ok_or_else(|| invalid("resource no longer owned"))?;
                // Drop before acknowledging retirement, so immediate ID reuse
                // gets new objects and cannot inherit old native descriptors.
                match owned.handle {
                    Handle::Pair(pair) => drop(pair),
                    Handle::Image(image) => drop(image),
                }
                Ok(json!({"released":id}))
            }
            STATUS if id == 0 && body.is_empty() => Ok(
                json!({"pid":std::process::id(),"resources":self.objects.values().map(|o|o.info.clone()).collect::<Vec<_>>(),"hardware_io":false,"stock":self.scope.stock,"directory_identity":self.scope.directory_identity}),
            ),
            STOP if id == 0 && body.is_empty() => {
                self.clear();
                Ok(json!({"stopped":true}))
            }
            POLL if id == 0 && body.len().is_multiple_of(4) && body.len() <= 33 * 4 => {
                let requested: Vec<u32> = body
                    .chunks_exact(4)
                    .map(|b| u32::from_le_bytes(b.try_into().expect("ID")))
                    .collect();
                let mut unique = std::collections::BTreeSet::new();
                for id in &requested {
                    if !unique.insert(*id)
                        || !self
                            .objects
                            .get(id)
                            .is_some_and(|o| matches!(o.handle, Handle::Pair(_)))
                    {
                        return Err(invalid(
                            "poll requires distinct currently owned FIFO resources",
                        ));
                    }
                }
                let control = requested
                    .iter()
                    .copied()
                    .find(|id| self.objects[id].info.kind == "control");
                let mut ids: Vec<_> = requested
                    .iter()
                    .copied()
                    .filter(|id| Some(*id) != control && *id > self.cursor)
                    .collect();
                ids.extend(
                    requested
                        .iter()
                        .copied()
                        .filter(|id| Some(*id) != control && *id <= self.cursor),
                );
                if let Some(id) = control {
                    ids.insert(0, id);
                }
                let mut events = Vec::new();
                let mut amount = 0;
                for id in ids {
                    if amount + crate::afx2daw::wire::MAX_PAYLOAD_BYTES + 5 > POLL_BYTES {
                        break;
                    }
                    let Handle::Pair(pair) =
                        &mut self.objects.get_mut(&id).expect("validated ID").handle
                    else {
                        unreachable!()
                    };
                    match pair.poll_receive(Instant::now(),Duration::from_secs(1)) {
                        Ok(Some(frame))=>{amount+=frame.len();events.push(json!({"id":id,"frame_hex":hex::encode(frame),"received_ns":monotonic_ns()?}));},
                        Ok(None)=>{},Err(error)=>events.push(json!({"id":id,"error":error.to_string().chars().take(256).collect::<String>()})),
                    }
                    if Some(id) != control {
                        self.cursor = id;
                    }
                }
                Ok(json!({"events":events}))
            }
            REPLY | EVENT if body.len() >= 8 => {
                let stamp = u64::from_le_bytes(body[..8].try_into().expect("deadline"));
                let left = stamp
                    .checked_sub(monotonic_ns()?)
                    .filter(|v| *v > 0 && *v <= 500_000_000)
                    .ok_or_else(|| invalid("FIFO output deadline expired or exceeds500ms"))?;
                let Some(Owned {
                    handle: Handle::Pair(pair),
                    ..
                }) = self.objects.get_mut(&id)
                else {
                    return Err(invalid("FIFO resource no longer owned"));
                };
                let deadline = Instant::now() + Duration::from_nanos(left);
                if op == REPLY {
                    pair.send_reply(&body[8..], deadline)?;
                } else {
                    let event = body
                        .get(8)
                        .copied()
                        .ok_or_else(|| invalid("missing FIFO event"))?;
                    pair.send_event(Event::try_from(event)?, &body[9..], deadline)?;
                }
                Ok(json!({"sent":true}))
            }
            _ => Err(invalid("unsupported resource command")),
        }
    }
}
impl Drop for Resources {
    fn drop(&mut self) {
        // A dead parent cannot send stock Close. Notify only the old owned
        // tunnel objects, within one bounded cleanup window, then unlink them.
        let until = Instant::now() + Duration::from_millis(250);
        for object in self
            .objects
            .values_mut()
            .filter(|o| o.info.kind == "tunnel")
        {
            if Instant::now() >= until {
                break;
            }
            if let Handle::Pair(pair) = &mut object.handle {
                let _ = pair.send_event(
                    Event::Command,
                    b"2",
                    until.min(Instant::now() + Duration::from_millis(20)),
                );
            }
        }
        self.clear();
    }
}
pub(super) fn monotonic_ns() -> io::Result<u64> {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    u64::try_from(t.tv_sec)
        .ok()
        .and_then(|s| s.checked_mul(1_000_000_000))
        .and_then(|s| s.checked_add(t.tv_nsec as u64))
        .ok_or_else(|| invalid("invalid monotonic time"))
}

fn header(op: u8, id: u32, length: usize) -> io::Result<[u8; HEADER]> {
    if length > IMAGE_MEMORY_BYTES {
        return Err(invalid("resource frame too large"));
    }
    let mut h = [0; HEADER];
    h[..4].copy_from_slice(b"ACRO");
    h[4] = VERSION;
    h[5] = op;
    h[8..12].copy_from_slice(&id.to_le_bytes());
    h[12..].copy_from_slice(&(length as u32).to_le_bytes());
    Ok(h)
}
fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "resource frame deadline expired"))
}
fn wait_socket(
    stream: &UnixStream,
    events: libc::c_short,
    deadline: Option<Instant>,
) -> io::Result<()> {
    loop {
        let milliseconds = match deadline {
            Some(until) => remaining(until)?
                .as_millis()
                .saturating_add(1)
                .min(i32::MAX as u128) as i32,
            None => -1,
        };
        let mut descriptor = libc::pollfd {
            fd: stream.as_raw_fd(),
            events,
            revents: 0,
        };
        let status = unsafe { libc::poll(&mut descriptor, 1, milliseconds) };
        if status > 0 {
            if descriptor.revents & libc::POLLNVAL != 0 {
                return Err(invalid("resource socket is invalid"));
            }
            // HUP can coexist with a complete buffered reply. Drain through
            // read(), rather than changing SO_RCVTIMEO on a closed Mac peer.
            return Ok(());
        }
        if status < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        if let Some(until) = deadline {
            remaining(until)?;
        }
    }
}
fn read_until(stream: &mut UnixStream, bytes: &mut [u8], deadline: Instant) -> io::Result<()> {
    let mut at = 0;
    while at < bytes.len() {
        wait_socket(stream, libc::POLLIN, Some(deadline))?;
        match stream.read(&mut bytes[at..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "resource parent closed mid-frame",
                ))
            }
            Ok(n) => at += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
fn write_until(stream: &mut UnixStream, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        wait_socket(stream, libc::POLLOUT, Some(deadline))?;
        match stream.write(bytes) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "resource channel stopped",
                ))
            }
            Ok(n) => bytes = &bytes[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
fn parse_header(h: &[u8; HEADER], limit: usize) -> io::Result<(u8, u32, usize)> {
    let len = u32::from_le_bytes(h[12..].try_into().expect("header")) as usize;
    if &h[..4] != b"ACRO" || h[4] != VERSION || h[6..8] != [0, 0] || len > limit {
        return Err(invalid("invalid resource frame header"));
    }
    Ok((
        h[5],
        u32::from_le_bytes(h[8..12].try_into().expect("header")),
        len,
    ))
}
#[cfg(not(target_os = "linux"))]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let (mut uid, mut gid) = (0, 0);
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}
/// Linux has no `getpeereid`; `SO_PEERCRED` reports the same peer owner.
#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}
fn same_user_socket(stream: &UnixStream) -> io::Result<()> {
    if peer_uid(stream)? != unsafe { libc::geteuid() } {
        return Err(invalid("resource peer owner differs"));
    }
    Ok(())
}

/// Serve one inherited, same-user socket. EOF, malformed framing, truncated
/// requests or write failure return through normal Drop of all owned handles.
/// A partial frame has a fixed deadline; an idle parent can retain resources.
pub fn serve(mut stream: UnixStream, scope: Scope) -> io::Result<()> {
    same_user_socket(&stream)?;
    stream.set_nonblocking(true)?;
    let mut resources = Resources {
        scope,
        next: 0,
        objects: BTreeMap::new(),
        cursor: 0,
    };
    loop {
        let mut h = [0; HEADER];
        let count = loop {
            wait_socket(&stream, libc::POLLIN, None)?;
            match stream.read(&mut h[..1]) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue
                }
                result => break result?,
            }
        };
        if count == 0 {
            return Ok(());
        }
        let deadline = Instant::now() + FRAME_BUDGET;
        read_until(&mut stream, &mut h[1..], deadline)?;
        let (op, id, len) = parse_header(&h, IMAGE_MEMORY_BYTES)?;
        // Only image publication can carry more than one byte. Reject before
        // allocating or waiting for an impossible control body.
        let size_ok = match op {
            CONTROL | RELEASE | STATUS | STOP => len == 0,
            TUNNEL | IMAGE => len == 1,
            PUBLISH => len <= IMAGE_MEMORY_BYTES,
            POLL => len <= 33 * 4 && len % 4 == 0,
            REPLY => (8..=MAX_REPLY_BYTES + 8).contains(&len),
            EVENT => (9..=MAX_REPLY_BYTES + 9).contains(&len),
            _ => false,
        };
        if !size_ok {
            return Err(invalid("invalid resource operation size"));
        }
        let mut body = vec![0; len];
        read_until(&mut stream, &mut body, deadline)?;
        let result = resources.command(op, id, &body);
        let stopped = op == STOP && result.is_ok();
        let reply = match result {
            Ok(value) => json!({"ok":true,"value":value}),
            Err(error) => {
                json!({"ok":false,"error":error.to_string().chars().take(256).collect::<String>()})
            }
        };
        let bytes = serde_json::to_vec(&reply)?;
        if bytes.len() > MAX_REPLY {
            return Err(invalid("resource reply exceeded bound"));
        }
        write_until(&mut stream, &header(op | 0x80, id, bytes.len())?, deadline)?;
        write_until(&mut stream, &bytes, deadline)?;
        if stopped {
            return Ok(());
        }
    }
}

/// Serial request client. Once a frame fails, the channel is permanently
/// closed so a late reply cannot be credited to a later resource operation.
pub struct Client {
    stream: UnixStream,
    failed: bool,
}
impl Client {
    pub(crate) fn close(&mut self) {
        self.failed = true;
        let _ = self.stream.shutdown(Shutdown::Both);
    }
    pub fn new(stream: UnixStream) -> io::Result<Self> {
        same_user_socket(&stream)?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            failed: false,
        })
    }
    pub fn command(&mut self, op: u8, id: u32, body: &[u8]) -> io::Result<Value> {
        if self.failed {
            return Err(invalid("resource channel is closed"));
        }
        match self.exchange(op, id, body) {
            Ok(Ok(value)) => Ok(value),
            // An isolated rejected command does not retire any other handle.
            Ok(Err(error)) => Err(io::Error::other(error)),
            Err(error) => {
                self.failed = true;
                let _ = self.stream.shutdown(Shutdown::Both);
                Err(error)
            }
        }
    }
    fn exchange(&mut self, op: u8, id: u32, body: &[u8]) -> io::Result<Result<Value, String>> {
        let deadline = Instant::now() + FRAME_BUDGET;
        write_until(&mut self.stream, &header(op, id, body.len())?, deadline)?;
        write_until(&mut self.stream, body, deadline)?;
        let mut h = [0; HEADER];
        read_until(&mut self.stream, &mut h, deadline)?;
        let (reply_op, reply_id, len) = parse_header(&h, MAX_REPLY)?;
        if reply_op != op | 0x80 || reply_id != id {
            return Err(invalid("resource reply identity differs"));
        }
        let mut data = vec![0; len];
        read_until(&mut self.stream, &mut data, deadline)?;
        let value: Value = serde_json::from_slice(&data)?;
        if value.as_object().map_or(0, |v| v.len()) != 2 {
            return Err(invalid("malformed resource reply"));
        }
        match value.get("ok").and_then(Value::as_bool) {
            Some(true) => value
                .get("value")
                .cloned()
                .map(Ok)
                .ok_or_else(|| invalid("resource reply has no value")),
            Some(false) => value
                .get("error")
                .and_then(Value::as_str)
                .filter(|s| s.len() <= 1024)
                .map(|e| Err(e.to_string()))
                .ok_or_else(|| invalid("malformed resource error")),
            None => Err(invalid("malformed resource result")),
        }
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn server_flock_stays_held_during_every_dependent_drop_regardless_of_id_order() {
        use std::{
            fs::OpenOptions,
            os::unix::fs::{OpenOptionsExt, PermissionsExt},
            sync::{Arc, Mutex},
        };
        struct Probe {
            control: bool,
            retire: Option<Box<dyn FnOnce()>>,
        }
        impl Drop for Probe {
            fn drop(&mut self) {
                self.retire.take().unwrap()();
            }
        }
        let directory = std::env::temp_dir().join(format!(
            "ac-resource-drop-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.join("lease");
        // A real separately opened flock probe detects whether control was
        // released while a dependent object's destructor was still running.
        for control_id in [1, 4] {
            let lease = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&path)
                .unwrap();
            assert_eq!(
                unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                0
            );
            let observations = Arc::new(Mutex::new(Vec::new()));
            let mut objects = BTreeMap::new();
            objects.insert(
                control_id,
                Probe {
                    control: true,
                    retire: Some(Box::new(move || drop(lease))),
                },
            );
            for id in [2, 3] {
                let path = path.clone();
                let observations = Arc::clone(&observations);
                objects.insert(
                    id,
                    Probe {
                        control: false,
                        retire: Some(Box::new(move || {
                            let probe = OpenOptions::new()
                                .read(true)
                                .write(true)
                                .open(path)
                                .unwrap();
                            let result = unsafe {
                                libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB)
                            };
                            let error = io::Error::last_os_error().raw_os_error();
                            observations.lock().unwrap().push((result, error));
                        })),
                    },
                );
            }
            drop_control_last(&mut objects, |o| o.control);
            assert!(objects.is_empty());
            assert_eq!(
                *observations.lock().unwrap(),
                vec![(-1, Some(libc::EWOULDBLOCK)); 2]
            );
            let next = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            assert_eq!(
                unsafe { libc::flock(next.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                0
            );
        }
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn frames_bound_memory_and_preserve_exact_operation_identity() {
        let h = header(PUBLISH, u32::MAX, IMAGE_MEMORY_BYTES).unwrap();
        assert_eq!(
            parse_header(&h, IMAGE_MEMORY_BYTES).unwrap(),
            (PUBLISH, u32::MAX, IMAGE_MEMORY_BYTES)
        );
        assert!(header(PUBLISH, 1, IMAGE_MEMORY_BYTES + 1).is_err());
        for index in [0, 4, 6, 7] {
            let mut bad = h;
            bad[index] ^= 1;
            assert!(parse_header(&bad, IMAGE_MEMORY_BYTES).is_err());
        }
        assert!(parse_header(&h, MAX_REPLY).is_err());
    }
    #[test]
    fn image_namespace_and_master_cannot_address_stock_or_foreign_paths() {
        let dir = std::env::temp_dir();
        for namespace in ["", "psm_AntImgM", "../not-a-scope", "abcdef012345678g"] {
            assert!(Scope::private(&dir, namespace).is_err());
        }
        let scope = Scope {
            directory: dir,
            namespace: "0123456789abcdef".into(),
            directory_identity: (0, 0),
            stock: false,
        };
        for master in [0, 3, 36, 255] {
            assert!(scope.image_names(master).is_err());
        }
        let names = scope.image_names(4).unwrap();
        assert_eq!(names.memory, "/acrm_0123456789abcdef_4");
        assert_eq!(names.semaphore, "/acrs_0123456789abcdef_4");
    }
    #[test]
    fn rejected_owner_commands_leave_client_channel_usable() {
        let (local, mut peer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            for (expected, reply) in [
                (RELEASE, json!({"ok":false,"error":"stale ID"})),
                (STATUS, json!({"ok":true,"value":{"resources":[]}})),
            ] {
                let mut h = [0; HEADER];
                peer.read_exact(&mut h).unwrap();
                let (op, id, len) = parse_header(&h, IMAGE_MEMORY_BYTES).unwrap();
                assert_eq!(op, expected);
                assert_eq!(len, 0);
                let bytes = serde_json::to_vec(&reply).unwrap();
                peer.write_all(&header(op | 0x80, id, bytes.len()).unwrap())
                    .unwrap();
                peer.write_all(&bytes).unwrap();
            }
        });
        let mut client = Client::new(local).unwrap();
        assert!(client.command(RELEASE, 99, &[]).is_err());
        assert!(!client.failed);
        assert_eq!(
            client.command(STATUS, 0, &[]).unwrap(),
            json!({"resources":[]})
        );
        worker.join().unwrap();
    }
    #[test]
    fn malformed_replies_poison_channel_before_any_later_command() {
        for malformed in [0, 1, 2] {
            let (local, mut peer) = UnixStream::pair().unwrap();
            let worker = std::thread::spawn(move || {
                let mut h = [0; HEADER];
                peer.read_exact(&mut h).unwrap();
                let bytes = serde_json::to_vec(&match malformed {
                    0 => json!({"ok":true,"value":{}}),
                    1 => json!({"ok":1,"value":{}}),
                    _ => json!({"ok":true,"value":{},"extra":1}),
                })
                .unwrap();
                peer.write_all(
                    &header(
                        STATUS | 0x80,
                        if malformed == 0 { 9 } else { 0 },
                        bytes.len(),
                    )
                    .unwrap(),
                )
                .unwrap();
                let _ = peer.write_all(&bytes);
            });
            let mut client = Client::new(local).unwrap();
            assert!(client.command(STATUS, 0, &[]).is_err());
            assert!(client.failed);
            assert!(client
                .command(STATUS, 0, &[])
                .unwrap_err()
                .to_string()
                .contains("closed"));
            worker.join().unwrap();
        }
    }
}
