//! Owned native-editor images. The renderer has no device token or GUI; its
//! bounded worker cannot stall control/tunnel polling or the sole HID worker.
use super::{
    editor::{Editor, Graph, Snapshot},
    raster::Rasterizer,
    Backend, Coordinator,
};
use ac_device::afx2daw_image::{ImageNames, ImagePublisher};
use ac_device::afx2daw_resource_client as resource;
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path, sync::mpsc, thread, time::Duration};

struct Request {
    master: u8,
    graph: Graph,
}
struct Completed {
    master: u8,
    graph: Graph,
    frame: Result<Vec<u8>, String>,
}
struct View {
    editor: Editor,
    publisher: Publisher,
    names: ImageNames,
    published: Option<Graph>,
    wanted: Graph,
    render_failed: bool,
}
enum Publisher {
    Local(ImagePublisher),
    Owned(resource::Image),
}
impl Publisher {
    fn publish(&mut self, frame: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Local(p) => p.publish(frame),
            Self::Owned(p) => p.publish(frame),
        }
    }
}
pub struct Editors {
    namespace: Option<String>,
    initial: Vec<u8>,
    views: BTreeMap<u8, View>,
    pending: BTreeMap<u8, Graph>,
    active: Option<u8>,
    last_served: u8,
    sender: Option<mpsc::SyncSender<Request>>,
    receiver: mpsc::Receiver<Completed>,
    worker: Option<thread::JoinHandle<()>>,
    resources: Option<std::sync::Arc<resource::Owner>>,
}
impl Editors {
    pub fn private(renderer: &Path, namespace: &str) -> Result<Self, String> {
        if namespace.is_empty()
            || namespace.len() > 12
            || !namespace.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err("private image namespace must be 1..12 letters or digits".into());
        }
        Self::new(renderer, Some(namespace.into()))
    }
    pub(super) fn stock(renderer: &Path) -> Result<Self, String> {
        Self::new(renderer, None)
    }
    pub(super) fn owned(
        renderer: &Path,
        resources: std::sync::Arc<resource::Owner>,
    ) -> Result<Self, String> {
        let mut result = Self::new(renderer, None)?;
        result.resources = Some(resources);
        Ok(result)
    }
    fn new(renderer: &Path, namespace: Option<String>) -> Result<Self, String> {
        let mut raster = Rasterizer::spawn(renderer)?;
        let initial=raster.render(&json!({"width":1000,"height":680,"ops":[
            {"kind":"rect","x":0,"y":0,"w":1000,"h":680,"color":[21,25,32]},
            {"kind":"text","x":24,"y":40,"w":940,"size":22,"color":[235,240,247],"text":"AntelopeControl"},
            {"kind":"text","x":24,"y":90,"w":940,"size":16,"color":[157,175,195],"text":"Preparing channel editor…"}
        ]}),Duration::from_secs(2))?;
        let (tx, rx) = mpsc::sync_channel::<Request>(0);
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("afx2daw-raster".into())
            .spawn(move || {
                while let Ok(request) = rx.recv() {
                    let frame = raster.render(&request.graph.display, Duration::from_secs(2));
                    if done_tx
                        .send(Completed {
                            master: request.master,
                            graph: request.graph,
                            frame,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            namespace,
            initial,
            views: BTreeMap::new(),
            pending: BTreeMap::new(),
            active: None,
            last_served: 0,
            sender: Some(tx),
            receiver: done_rx,
            worker: Some(worker),
            resources: None,
        })
    }
    pub fn open(&mut self, snapshot: &Snapshot) -> Result<(), String> {
        if self.views.contains_key(&snapshot.key.master) {
            return Err("editor image already owned".into());
        }
        let (names, mut publisher) = if let Some(resources) = &self.resources {
            let image = resources
                .image(snapshot.key.master)
                .map_err(|e| e.to_string())?;
            (image.names(), Publisher::Owned(image))
        } else {
            let names = match &self.namespace {
                Some(namespace) => ImageNames {
                    memory: format!("/acfi_{namespace}_{}", snapshot.key.master),
                    semaphore: format!("/acfs_{namespace}_{}", snapshot.key.master),
                },
                None => ImageNames::stock(snapshot.key.master).map_err(|e| e.to_string())?,
            };
            let publisher = ImagePublisher::create(&names).map_err(|e| e.to_string())?;
            (names, Publisher::Local(publisher))
        };
        publisher
            .publish(&self.initial)
            .map_err(|e| e.to_string())?;
        let mut editor = Editor::default();
        let wanted = editor.draw(snapshot)?;
        self.pending.insert(snapshot.key.master, wanted.clone());
        self.views.insert(
            snapshot.key.master,
            View {
                editor,
                publisher,
                names,
                published: None,
                wanted,
                render_failed: false,
            },
        );
        Ok(())
    }
    pub fn images(&self) -> Value {
        Value::Array(self.views.iter().map(|(master,view)|json!({"master":master,"memory":view.names.memory,"semaphore":view.names.semaphore,"interactive":view.published.is_some() && !view.render_failed,"render_failed":view.render_failed})).collect())
    }
    pub(super) fn retire(&mut self, master: u8) {
        self.views.remove(&master);
        self.pending.remove(&master);
        // An in-flight render retains its old lease/generation in Graph. Its
        // completion is discarded if this address has acquired a new owner.
    }
    pub fn mouse<B: Backend>(
        &mut self,
        coordinator: &mut Coordinator<B>,
        master: u8,
        frame: &[u8],
    ) -> Result<(), String> {
        let snapshot = coordinator.editor_snapshot(master)?;
        let view = self
            .views
            .get_mut(&master)
            .ok_or("editor has no owned image")?;
        if view.render_failed {
            return Err("editor renderer stopped; saved settings are retained".into());
        }
        let graph = view.published.as_ref().ok_or("editor image is not ready")?;
        if let Some(action) = view.editor.mouse(&snapshot, graph, frame)? {
            if let Err(error) = coordinator.editor_apply(action) {
                view.editor.message = Some(error.clone());
                return Err(error);
            }
            view.editor.message = None;
        }
        Ok(())
    }
    pub fn tick<B: Backend>(&mut self, coordinator: &Coordinator<B>) -> Result<(), String> {
        let retired: Vec<_> = self
            .views
            .keys()
            .filter(|m| coordinator.editor_snapshot(**m).is_err())
            .copied()
            .collect();
        for master in retired {
            self.views.remove(&master);
            self.pending.remove(&master);
        }
        for (master, view) in &mut self.views {
            if view.render_failed {
                continue;
            }
            view.wanted = view.editor.draw(&coordinator.editor_snapshot(*master)?)?;
            if view
                .published
                .as_ref()
                .is_none_or(|g| g.display != view.wanted.display || !g.same_view(&view.wanted))
            {
                self.pending.insert(*master, view.wanted.clone());
            } else {
                self.pending.remove(master);
            }
        }
        if let Ok(done) = self.receiver.try_recv() {
            if self.active != Some(done.master) {
                return Err("renderer completion has no owner".into());
            }
            self.active = None;
            if let Some(view) = self.views.get_mut(&done.master) {
                match done.frame {
                    Err(error) => {
                        view.render_failed = true;
                        view.editor.message = Some(error);
                        view.published = None;
                        self.pending.remove(&done.master);
                    }
                    Ok(frame)
                        if done.graph.same_view(&view.wanted)
                            && done.graph.display == view.wanted.display =>
                    {
                        view.publisher.publish(&frame).map_err(|e| e.to_string())?;
                        view.published = Some(done.graph);
                        self.pending.remove(&done.master);
                    }
                    Ok(_) => {} // Never attach newer hit regions to older pixels.
                }
            }
        }
        if self.active.is_none() {
            if let Some(master) = self
                .pending
                .keys()
                .find(|m| **m > self.last_served)
                .or_else(|| self.pending.keys().next())
                .copied()
            {
                let request = Request {
                    master,
                    graph: self.pending[&master].clone(),
                };
                match self
                    .sender
                    .as_ref()
                    .ok_or("renderer dispatcher stopped")?
                    .try_send(request)
                {
                    Ok(()) => {
                        self.active = Some(master);
                        self.last_served = master;
                        self.pending.remove(&master);
                    }
                    Err(mpsc::TrySendError::Full(_)) => {}
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        return Err("renderer dispatcher stopped".into())
                    }
                }
            }
        }
        Ok(())
    }
}
impl Drop for Editors {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
