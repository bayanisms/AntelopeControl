//! Control/tunnel event-loop integration for private and explicit stock hosting.
use super::*;
use ac_device::afx2daw_resource_client as resource;
use ac_device::afx2daw_transport::{DirectoryPolicy, Event, FifoPair};
use std::{path::PathBuf, time::Instant};

enum Endpoint {
    Local(FifoPair),
    Owned(resource::Pair),
}
impl Endpoint {
    fn adopted_pipe_count(&self) -> usize {
        match self {
            Self::Local(p) => p.adopted_pipe_count(),
            Self::Owned(p) => p.adopted_pipe_count(),
        }
    }
    fn poll_receive(
        &mut self,
        now: Instant,
        timeout: Duration,
    ) -> std::io::Result<Option<Vec<u8>>> {
        match self {
            Self::Local(p) => p.poll_receive(now, timeout),
            Self::Owned(p) => p.poll_receive(now, timeout),
        }
    }
    fn send_reply(&mut self, data: &[u8], until: Instant) -> std::io::Result<()> {
        match self {
            Self::Local(p) => p.send_reply(data, until),
            Self::Owned(p) => p.send_reply(data, until),
        }
    }
    fn send_event(&mut self, event: Event, data: &[u8], until: Instant) -> std::io::Result<()> {
        match self {
            Self::Local(p) => p.send_event(event, data, until),
            Self::Owned(p) => p.send_event(event, data, until),
        }
    }
    fn allocation_deadline(&self) -> Instant {
        (match self {
            Self::Local(_) => Instant::now(),
            Self::Owned(p) => p.received_at().unwrap_or_else(Instant::now),
        }) + Duration::from_millis(4500)
    }
}

pub struct ControlServer<B: Backend> {
    pub(super) coordinator: Coordinator<B>,
    directory: PathBuf,
    stock: bool,
    tunnels: BTreeMap<u8, Endpoint>,
    request_errors: VecDeque<String>,
    editors: Option<super::presentation::Editors>,
    pub(super) pending_allocation: Option<(Vec<u8>, Instant)>,
    // Drop tunnels/images before the control capability and process owner.
    control: Endpoint,
    resources: Option<Arc<resource::Owner>>,
}
impl<B: Backend> ControlServer<B> {
    /// Uses the real stock envelopes/names inside a private0700 directory.
    /// No global stock pipe or image object is exposed by this constructor.
    pub fn bind_private(coordinator: Coordinator<B>, directory: &Path) -> Result<Self, String> {
        Self::bind(coordinator, directory, false)
    }
    pub(super) fn bind_stock(coordinator: Coordinator<B>) -> Result<Self, String> {
        Self::bind(coordinator, Path::new("/tmp"), true)
    }
    fn bind(coordinator: Coordinator<B>, directory: &Path, stock: bool) -> Result<Self, String> {
        let policy = if stock {
            DirectoryPolicy::StockTemporary
        } else {
            DirectoryPolicy::Private
        };
        let control = FifoPair::control(directory, policy).map_err(|e| e.to_string())?;
        Ok(Self {
            coordinator,
            directory: directory.into(),
            stock,
            control: Endpoint::Local(control),
            tunnels: BTreeMap::new(),
            request_errors: VecDeque::new(),
            editors: None,
            pending_allocation: None,
            resources: None,
        })
    }
    pub fn bind_owned(
        coordinator: Coordinator<B>,
        resources: Arc<resource::Owner>,
    ) -> Result<Self, String> {
        let control = resources.control().map_err(|e| e.to_string())?;
        Ok(Self {
            coordinator,
            directory: resources.directory().into(),
            stock: resources.is_stock(),
            tunnels: BTreeMap::new(),
            request_errors: VecDeque::new(),
            editors: None,
            pending_allocation: None,
            control: Endpoint::Owned(control),
            resources: Some(resources),
        })
    }
    pub(super) fn resource_owner_pid(&self) -> Option<u32> {
        self.resources.as_ref().map(|r| r.pid())
    }
    fn new_tunnel(&self, master: u8) -> Result<Endpoint, String> {
        match &self.resources {
            Some(r) => r.tunnel(master).map(Endpoint::Owned),
            None => FifoPair::tunnel(&self.directory, self.policy(), master).map(Endpoint::Local),
        }
        .map_err(|e| e.to_string())
    }
    /// Explicit private harness activation; these names are never the global
    /// stock image objects, and no vendor plugin or GUI is launched here.
    pub fn enable_private_editor(
        &mut self,
        renderer: &Path,
        namespace: &str,
    ) -> Result<(), String> {
        if self.stock || self.editors.is_some() || !self.tunnels.is_empty() {
            return Err("enable editor before client allocation".into());
        }
        self.editors = Some(match &self.resources {
            Some(r) => super::presentation::Editors::owned(renderer, Arc::clone(r))?,
            None => super::presentation::Editors::private(renderer, namespace)?,
        });
        Ok(())
    }
    pub(super) fn enable_stock_editor(&mut self, renderer: &Path) -> Result<(), String> {
        if !self.stock || self.editors.is_some() || !self.tunnels.is_empty() {
            return Err(
                "enable stock editor on its sole stock endpoint owner before allocation".into(),
            );
        }
        self.editors = Some(match &self.resources {
            Some(r) => super::presentation::Editors::owned(renderer, Arc::clone(r))?,
            None => super::presentation::Editors::stock(renderer)?,
        });
        Ok(())
    }
    pub(super) fn is_stock(&self) -> bool {
        self.stock
    }
    pub(super) fn control_pipes_adopted(&self) -> usize {
        self.control.adopted_pipe_count()
    }
    pub(super) fn last_request_error(&self) -> Option<&str> {
        self.request_errors.back().map(String::as_str)
    }
    pub(super) fn editor_images(&self) -> Value {
        self.editors
            .as_ref()
            .map(|e| e.images())
            .unwrap_or_else(|| json!([]))
    }
    fn policy(&self) -> DirectoryPolicy {
        if self.stock {
            DirectoryPolicy::StockTemporary
        } else {
            DirectoryPolicy::Private
        }
    }
    pub fn status(&self) -> Value {
        json!({"coordinator":self.coordinator.status(),"transport_scope":if self.stock {"stock"} else {"private"},"resource_owner_pid":self.resource_owner_pid(),"control_pipes_adopted":self.control.adopted_pipe_count(),"open_tunnels":self.tunnels.keys().collect::<Vec<_>>(),"request_errors":self.request_errors,"editor_images":self.editors.as_ref().map(|e|e.images())})
    }
    pub(super) fn restore_saved_tunnels(&mut self) -> Result<(), String> {
        let masters: Vec<_> = self
            .coordinator
            .channels
            .values()
            .filter(|c| c.phase != "retired")
            .map(|c| c.key.master)
            .collect();
        for master in masters {
            let tunnel = self.new_tunnel(master)?;
            self.tunnels.insert(master, tunnel);
            if let Some(editors) = &mut self.editors {
                editors.open(&self.coordinator.editor_snapshot(master)?)?;
            }
        }
        Ok(())
    }
    fn note(&mut self, e: String) {
        if self.request_errors.len() == 16 {
            self.request_errors.pop_front();
        }
        self.request_errors.push_back(e);
    }
    pub fn step(&mut self) -> Result<(), String> {
        let result = self.step_inner();
        if let Err(ref error) = result {
            self.coordinator.fail(error.clone());
        }
        result
    }
    fn step_inner(&mut self) -> Result<(), String> {
        if let Some(resources) = &self.resources {
            resources.poll().map_err(|e| e.to_string())?;
        }
        self.coordinator.poll()?;
        // Release old FIFO/image names before processing the next allocation:
        // stock can immediately reuse the same physical master address.
        let retired: Vec<_> = self
            .tunnels
            .keys()
            .copied()
            .filter(|master| {
                self.coordinator
                    .channels
                    .get(master)
                    .is_some_and(|c| c.phase == "retired")
            })
            .collect();
        for master in retired {
            if let Some(mut tunnel) = self.tunnels.remove(&master) {
                // Stock VirtualCommands.Close=2 is JSON-encoded by send_to_daw.
                // Old clients retain the old unlinked FIFO inode; their late
                // tunnel writes cannot reach a subsequent allocation.
                if let Err(error) = tunnel.send_event(
                    Event::Command,
                    b"2",
                    Instant::now() + Duration::from_millis(20),
                ) {
                    self.note(error.to_string());
                }
            }
            if let Some(editors) = &mut self.editors {
                editors.retire(master);
            }
        }
        let now = Instant::now();
        let busy = self.coordinator.inflight || !self.coordinator.pending.is_empty();
        let request = if let Some((frame, deadline)) = self.pending_allocation.take() {
            if busy && now < deadline {
                self.pending_allocation = Some((frame, deadline));
                None
            } else {
                Some((frame, deadline))
            }
        } else {
            self.control
                .poll_receive(now, Duration::from_secs(1))
                .map_err(|e| e.to_string())?
                .map(|frame| (frame, self.control.allocation_deadline()))
        };
        if let Some((frame, deadline)) = request {
            let command = wire::decode_control_frame(&frame);
            let allocation = matches!(
                command,
                Ok(StockCommand::GetAfxChannel { .. } | StockCommand::GetAfxPair { .. })
            );
            // A plugin can reopen while the preceding release still runs.
            // Keep one framed request, continue polling the existing worker,
            // and spend only the remaining native startup deadline allocating.
            if allocation && busy && now < deadline {
                self.pending_allocation = Some((frame, deadline));
            } else {
                if allocation && Instant::now() >= deadline {
                    self.note("native allocation exceeded its shared startup deadline before reserving a new owner".into());
                }
                let reply = match self.coordinator.control_with_allocation_timeout(
                    &frame,
                    deadline.saturating_duration_since(Instant::now()),
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        self.note(e);
                        vec![255]
                    }
                };
                if allocation && reply.first().is_some_and(|n| (4..=35).contains(n)) {
                    let master = reply[0];
                    let tunnel = self.new_tunnel(master)?;
                    self.tunnels.insert(master, tunnel);
                    if let Some(editors) = &mut self.editors {
                        editors.open(&self.coordinator.editor_snapshot(master)?)?;
                    }
                }
                self.control
                    .send_reply(&reply, Instant::now() + Duration::from_millis(500))
                    .map_err(|e| e.to_string())?;
            }
        }
        let masters: Vec<_> = self.tunnels.keys().copied().collect();
        for master in masters {
            let phase = self
                .coordinator
                .channels
                .get(&master)
                .ok_or("tunnel has no local owner")?
                .phase;
            if phase == "retired" {
                self.tunnels.remove(&master);
                continue;
            }
            if let Some(frame) = self
                .tunnels
                .get_mut(&master)
                .expect("listed tunnel")
                .poll_receive(Instant::now(), Duration::from_secs(1))
                .map_err(|e| e.to_string())?
            {
                let result = match frame[4] {
                    32 => self.coordinator.parameter(master, &frame),
                    64 => wire::decode_tunnel_ping_frame(&frame)
                        .map_err(|e| e.to_string())
                        .and_then(|_| {
                            self.tunnels
                                .get_mut(&master)
                                .expect("listed tunnel")
                                .send_event(
                                    Event::Control,
                                    &[1],
                                    Instant::now() + Duration::from_millis(100),
                                )
                                .map_err(|e| e.to_string())
                        }),
                    1 => self
                        .editors
                        .as_mut()
                        .ok_or("native editor is not enabled".into())
                        .and_then(|editors| editors.mouse(&mut self.coordinator, master, &frame)),
                    _ => Err("unsupported native tunnel event".into()),
                };
                if let Err(e) = result {
                    self.note(e);
                }
            }
        }
        if let Some(editors) = &mut self.editors {
            editors.tick(&self.coordinator)?;
        }
        for (master, frame) in self.coordinator.take_feedback(16) {
            if let Some(tunnel) = self.tunnels.get_mut(&master) {
                if let Err(error) = tunnel.send_event(
                    Event::Parameter,
                    &frame[5..],
                    Instant::now() + Duration::from_millis(20),
                ) {
                    self.note(error.to_string());
                }
            }
        }
        Ok(())
    }
    pub fn can_close(&self) -> bool {
        self.pending_allocation.is_none()
            && self
                .coordinator
                .channels
                .values()
                .all(|c| c.phase == "retired")
            && !self.coordinator.inflight
            && self.coordinator.pending.is_empty()
            && self.coordinator.recovery.is_none()
            && self.coordinator.unacknowledged.is_empty()
    }
    pub fn close(&mut self) -> Result<(), String> {
        self.coordinator.close()
    }
}
