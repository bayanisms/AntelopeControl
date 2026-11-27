//! Connection-bound proxies. Only the child owns FIFO paths, decoders, image
//! mappings and the stock server lock; all hardware authority stays in parent.
use crate::{
    afx2daw_image::{ImageNames, IMAGE_MEMORY_BYTES},
    afx2daw_resource_owner::{self as protocol, Client, Resource, Scope},
    afx2daw_transport::{Event, MAX_REPLY_BYTES},
};
use parking_lot::Mutex;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io,
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
fn invalid(s: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, s)
}
pub const CHILD_ARGUMENT: &str = "--afx-resource-owner";

/// Call before normal daemon initialization. This mode has no live-HID token,
/// schema, device backend, renderer or RPC listener, only its inherited socket.
pub fn child_entry(args: &[OsString]) -> Option<io::Result<()>> {
    if args.first().is_none_or(|a| a != CHILD_ARGUMENT) {
        return None;
    }
    Some((|| {
        if std::env::var_os(crate::LIVE_HID_ENV).is_some() || args.len() != 4 {
            return Err(invalid(
                "invalid resource-owner child authority or arguments",
            ));
        }
        let scope = if args[1] == "private" {
            Scope::private(
                Path::new(&args[2]),
                args[3]
                    .to_str()
                    .ok_or_else(|| invalid("invalid private namespace"))?,
            )?
        } else if args[1] == "stock" && args[3].is_empty() {
            let scope = Scope::stock()?;
            if Path::new(&args[2]).canonicalize()? != scope.directory() {
                return Err(invalid("invalid stock resource directory"));
            }
            scope
        } else {
            return Err(invalid("unknown resource-owner scope"));
        };
        protocol::serve(unsafe { UnixStream::from_raw_fd(0) }, scope)
    })())
}

struct Received {
    frame: Vec<u8>,
    at: Instant,
}
struct Connection {
    client: Client,
    child: Child,
    resources: BTreeMap<u32, Resource>,
    inbox: BTreeMap<u32, Received>,
}
impl Connection {
    fn command(&mut self, op: u8, id: u32, body: &[u8]) -> io::Result<Value> {
        if self.child.try_wait()?.is_some() {
            self.client.close();
            return Err(invalid("AFX2DAW resource helper stopped"));
        }
        self.client.command(op, id, body)
    }
    fn corrupt(&mut self) -> io::Error {
        self.client.close();
        invalid("AFX2DAW resource helper returned invalid data")
    }
}
pub struct Owner {
    connection: Mutex<Connection>,
    scope: Scope,
    pid: u32,
}
impl Owner {
    pub fn spawn(executable: &Path, scope: Scope) -> io::Result<Arc<Self>> {
        if !executable.is_absolute() || !executable.is_file() {
            return Err(invalid("resource helper executable is unavailable"));
        }
        let (parent, child_socket) = UnixStream::pair()?;
        // Validate/configure our socket before spawning: failure must not leave
        // an untracked child whose handle is discarded without reaping it.
        let client = Client::new(parent)?;
        let child = Command::new(executable)
            .arg(CHILD_ARGUMENT)
            .arg(if scope.is_stock() { "stock" } else { "private" })
            .arg(scope.directory())
            .arg(scope.namespace())
            .env_remove(crate::LIVE_HID_ENV)
            .stdin(Stdio::from(OwnedFd::from(child_socket)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let pid = child.id();
        let result = Arc::new(Self {
            connection: Mutex::new(Connection {
                client,
                child,
                resources: BTreeMap::new(),
                inbox: BTreeMap::new(),
            }),
            scope,
            pid,
        });
        {
            let mut connection = result.connection.lock();
            let status = connection.command(protocol::STATUS, 0, &[])?;
            if status["pid"].as_u64() != Some(u64::from(pid))
                || status["stock"].as_bool() != Some(result.scope.is_stock())
                || status["directory_identity"] != serde_json::json!(result.scope.identity())
                || status["resources"].as_array().is_none_or(|v| !v.is_empty())
            {
                return Err(connection.corrupt());
            }
        }
        Ok(result)
    }
    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub fn directory(&self) -> &Path {
        self.scope.directory()
    }
    pub fn is_stock(&self) -> bool {
        self.scope.is_stock()
    }
    fn create(self: &Arc<Self>, op: u8, master: Option<u8>) -> io::Result<Lease> {
        let expected_names = match op {
            protocol::CONTROL => vec![
                "ANTELOPE_CONTROL_PIPE_IN".into(),
                "ANTELOPE_CONTROL_PIPE_OUT".into(),
            ],
            protocol::TUNNEL => {
                let m = master.ok_or_else(|| invalid("missing master"))?;
                self.scope.image_names(m)?;
                vec![
                    format!("ANTELOPE_EVENT_IN_PIPE{m}"),
                    format!("ANTELOPE_EVENT_OUT_PIPE{m}"),
                ]
            }
            protocol::IMAGE => {
                let n = self
                    .scope
                    .image_names(master.ok_or_else(|| invalid("missing master"))?)?;
                vec![n.memory, n.semaphore]
            }
            _ => return Err(invalid("unsupported resource capability")),
        };
        let mut connection = self.connection.lock();
        let raw = connection.command(op, 0, &master.into_iter().collect::<Vec<_>>())?;
        let resource: Resource = match serde_json::from_value(raw["resource"].clone()) {
            Ok(v) => v,
            Err(_) => return Err(connection.corrupt()),
        };
        let kind = match op {
            protocol::CONTROL => "control",
            protocol::TUNNEL => "tunnel",
            _ => "image",
        };
        if resource.id == 0
            || connection.resources.contains_key(&resource.id)
            || resource.kind != kind
            || resource.master != master
            || resource.names != expected_names
            || resource.adopted_pipes > 2
        {
            return Err(connection.corrupt());
        }
        connection.resources.insert(resource.id, resource.clone());
        Ok(Lease {
            owner: Arc::clone(self),
            resource,
        })
    }
    pub fn control(self: &Arc<Self>) -> io::Result<Pair> {
        Ok(Pair {
            lease: self.create(protocol::CONTROL, None)?,
            close_attempted: false,
            last_received: None,
        })
    }
    pub fn tunnel(self: &Arc<Self>, master: u8) -> io::Result<Pair> {
        Ok(Pair {
            lease: self.create(protocol::TUNNEL, Some(master))?,
            close_attempted: false,
            last_received: None,
        })
    }
    pub fn image(self: &Arc<Self>, master: u8) -> io::Result<Image> {
        Ok(Image {
            lease: self.create(protocol::IMAGE, Some(master))?,
        })
    }
    /// At most one queued frame per FIFO. Busy control constructors therefore
    /// stop prefetched reads while other tunnels remain responsive.
    pub fn poll(&self) -> io::Result<()> {
        let mut connection = self.connection.lock();
        let ids: BTreeSet<_> = connection
            .resources
            .iter()
            .filter(|(id, r)| r.kind != "image" && !connection.inbox.contains_key(id))
            .map(|(id, _)| *id)
            .collect();
        let body: Vec<_> = ids.iter().flat_map(|id| id.to_le_bytes()).collect();
        let reply = connection.command(protocol::POLL, 0, &body)?;
        let Some(events) = reply["events"].as_array().filter(|v| v.len() <= 33) else {
            return Err(connection.corrupt());
        };
        let mut seen = BTreeSet::new();
        for event in events {
            let Some(id) = event["id"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|id| ids.contains(id) && seen.insert(*id))
            else {
                return Err(connection.corrupt());
            };
            if let Some(error) = event["error"].as_str() {
                return Err(io::Error::other(format!(
                    "AFX2DAW endpoint stopped: {error}"
                )));
            }
            let Some(encoded) = event["frame_hex"]
                .as_str()
                .filter(|s| s.len() <= 2 * (crate::afx2daw::wire::MAX_PAYLOAD_BYTES + 5))
            else {
                return Err(connection.corrupt());
            };
            let frame = match hex::decode(encoded) {
                Ok(v) => v,
                Err(_) => return Err(connection.corrupt()),
            };
            if frame.len() < 5
                || u32::from_le_bytes(frame[..4].try_into().expect("header")) as usize + 5
                    != frame.len()
            {
                return Err(connection.corrupt());
            }
            let control = connection.resources[&id].kind == "control";
            if if control {
                frame[4] != 4
            } else {
                ![1, 2, 32, 64].contains(&frame[4])
            } {
                return Err(connection.corrupt());
            }
            let Some(age) = event["received_ns"]
                .as_u64()
                .and_then(|stamp| protocol::monotonic_ns().ok()?.checked_sub(stamp))
            else {
                return Err(connection.corrupt());
            };
            let Some(at) = Instant::now().checked_sub(Duration::from_nanos(age)) else {
                return Err(connection.corrupt());
            };
            connection.inbox.insert(id, Received { frame, at });
        }
        Ok(())
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        let connection = self.connection.get_mut();
        connection.client.close();
        let until = Instant::now() + Duration::from_millis(1500);
        loop {
            match connection.child.try_wait() {
                Ok(Some(_)) => break,
                Err(_) => break,
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
                _ => {
                    tracing::warn!(
                        pid = self.pid,
                        "resource helper did not exit; unknown IPC objects were retained"
                    );
                    break;
                }
            }
        }
    }
}
struct Lease {
    owner: Arc<Owner>,
    resource: Resource,
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut connection = self.owner.connection.lock();
        let id = self.resource.id;
        connection.inbox.remove(&id);
        connection.resources.remove(&id);
        if let Err(error) = connection.command(protocol::RELEASE, id, &[]) {
            tracing::debug!(id,%error,"resource release deferred to owner EOF");
        }
    }
}
pub struct Pair {
    lease: Lease,
    close_attempted: bool,
    last_received: Option<Instant>,
}
impl Pair {
    pub fn adopted_pipe_count(&self) -> usize {
        self.lease.resource.adopted_pipes
    }
    pub fn poll_receive(
        &mut self,
        _now: Instant,
        incomplete: Duration,
    ) -> io::Result<Option<Vec<u8>>> {
        if incomplete != Duration::from_secs(1) {
            return Err(invalid(
                "remote FIFO requires the stock one-second partial-frame budget",
            ));
        }
        Ok(self
            .lease
            .owner
            .connection
            .lock()
            .inbox
            .remove(&self.lease.resource.id)
            .map(|received| {
                self.last_received = Some(received.at);
                received.frame
            }))
    }
    pub fn received_at(&self) -> Option<Instant> {
        self.last_received
    }
    fn send(
        &mut self,
        op: u8,
        event: Option<Event>,
        payload: &[u8],
        until: Instant,
    ) -> io::Result<()> {
        if payload.len() > MAX_REPLY_BYTES {
            return Err(invalid("FIFO output exceeds bound"));
        }
        let mut connection = self.lease.owner.connection.lock();
        let left = until
            .checked_duration_since(Instant::now())
            .filter(|v| !v.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "FIFO output deadline expired"))?
            .min(Duration::from_millis(500));
        let stamp = protocol::monotonic_ns()?
            .checked_add(left.as_nanos() as u64)
            .ok_or_else(|| invalid("FIFO output time overflow"))?;
        let mut body = stamp.to_le_bytes().to_vec();
        if let Some(event) = event {
            body.push(event as u8);
        }
        body.extend_from_slice(payload);
        let reply = connection.command(op, self.lease.resource.id, &body)?;
        if reply["sent"] != true {
            return Err(connection.corrupt());
        }
        Ok(())
    }
    pub fn send_reply(&mut self, payload: &[u8], until: Instant) -> io::Result<()> {
        self.send(protocol::REPLY, None, payload, until)
    }
    pub fn send_event(&mut self, event: Event, payload: &[u8], until: Instant) -> io::Result<()> {
        if event == Event::Command && payload == b"2" {
            self.close_attempted = true;
        }
        self.send(protocol::EVENT, Some(event), payload, until)
    }
}
impl Drop for Pair {
    fn drop(&mut self) {
        if self.lease.resource.kind == "tunnel" && !self.close_attempted {
            let _ = self.send_event(
                Event::Command,
                b"2",
                Instant::now() + Duration::from_millis(20),
            );
        }
    }
}
pub struct Image {
    lease: Lease,
}
impl Image {
    pub fn names(&self) -> ImageNames {
        ImageNames {
            memory: self.lease.resource.names[0].clone(),
            semaphore: self.lease.resource.names[1].clone(),
        }
    }
    pub fn publish(&mut self, frame: &[u8]) -> io::Result<()> {
        let decoded = crate::afx2daw_image::decode_image(frame)?;
        if frame.len() != 8 + decoded.pixels.len() || frame.len() > IMAGE_MEMORY_BYTES {
            return Err(invalid("image publication requires one complete frame"));
        }
        let mut connection = self.lease.owner.connection.lock();
        let reply = connection.command(protocol::PUBLISH, self.lease.resource.id, frame)?;
        if reply["published"] != true {
            return Err(connection.corrupt());
        }
        Ok(())
    }
}
