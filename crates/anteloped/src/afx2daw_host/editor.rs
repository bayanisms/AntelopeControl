//! Pure native plugin editor layout and hit testing. Pixels are rasterized by a
//! headless helper; actions retain the exact displayed owner and generation.
use super::*;
use ac_ipc::{afx2daw::NativeParameterEdit, AfxRackEdit};
use std::sync::OnceLock;
const WIDTH: u32 = 1000;
const HEIGHT: u32 = 680;
const PER_PAGE: usize = 18;
fn data() -> Result<&'static Value, String> {
    static DATA: OnceLock<Result<Value, String>> = OnceLock::new();
    DATA.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../../devices/discrete4/fixtures/afx2daw_editor_stock_1.9.22.json"
        ))
        .map_err(|e| e.to_string())
    })
    .as_ref()
    .map_err(Clone::clone)
}
fn effect(tid: u8) -> Result<&'static Value, String> {
    data()?["effects"]
        .as_array()
        .and_then(|v| {
            v.iter()
                .find(|e| e["type_id"].as_u64() == Some(u64::from(tid)))
        })
        .ok_or_else(|| "unknown native editor effect".into())
}
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub key: ChannelKey,
    pub generation: u64,
    pub slots: u8,
    pub desired: settings::Document,
    pub confirmed: settings::Document,
    pub phase: String,
    pub error: Option<String>,
    pub available: BTreeMap<u8, u8>,
    pub editable: bool,
    pub hardware: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub key: ChannelKey,
    pub generation: u64,
}
#[derive(Clone, Debug)]
pub enum Action {
    Field {
        target: Target,
        slot: u8,
        type_id: u8,
        edit: NativeParameterEdit,
    },
    Parameter {
        target: Target,
        frame: Vec<u8>,
    },
    Replace {
        target: Target,
        document: settings::Document,
    },
    Rack {
        target: Target,
        edit: AfxRackEdit,
        document: settings::Document,
    },
}
impl Action {
    pub fn target(&self) -> Target {
        match self {
            Self::Field { target, .. }
            | Self::Parameter { target, .. }
            | Self::Replace { target, .. }
            | Self::Rack { target, .. } => *target,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}
impl Rect {
    fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}
#[derive(Clone, Debug, PartialEq)]
enum Hit {
    Select(usize),
    Library(bool),
    Page(i32),
    Pick(usize),
    Model(u8),
    Parameter { slot: usize, index: usize },
    Extra { slot: usize, name: String },
    Remove(usize),
    Move(usize, i32),
}
#[derive(Clone, Debug)]
pub struct Region {
    pub rect: Rect,
    pub label: String,
    hit: Hit,
}
#[derive(Clone, Debug)]
pub struct Graph {
    pub target: Target,
    layout: Value,
    view_revision: u64,
    pub display: Value,
    pub regions: Vec<Region>,
}
impl Graph {
    pub fn same_view(&self, other: &Graph) -> bool {
        self.target == other.target
            && self.layout == other.layout
            && self.view_revision == other.view_revision
    }
}
#[derive(Clone, Debug)]
struct Gesture {
    target: Target,
    hit: Hit,
    rect: Rect,
}
#[derive(Clone, Debug)]
enum Overlay {
    Library { presets: bool, page: usize },
    Models,
}
#[derive(Default)]
pub struct Editor {
    view_revision: u64,
    selected: usize,
    page: usize,
    overlay: Option<Overlay>,
    gesture: Option<Gesture>,
    pub message: Option<String>,
}
#[derive(Debug)]
pub struct Mouse {
    pub x: f64,
    pub y: f64,
    pub wheel_y: f64,
    pub mods: u32,
    pub kind: u32,
}
impl Mouse {
    pub fn decode(frame: &[u8]) -> Result<Self, String> {
        if frame.len() != 29 || frame[..4] != (24u32).to_le_bytes() || frame[4] != 1 {
            return Err("invalid native mouse envelope".into());
        }
        let value = |at| {
            f64::from(f32::from_le_bytes(
                frame[at..at + 4].try_into().expect("mouse field"),
            ))
        };
        let x = value(5);
        let y = value(9);
        let wheel_x = value(13);
        let wheel_y = value(17);
        let mods = u32::from_le_bytes(frame[21..25].try_into().expect("mouse modifiers"));
        let kind = u32::from_le_bytes(frame[25..29].try_into().expect("mouse type"));
        if ![x, y, wheel_x, wheel_y]
            .iter()
            .all(|n| n.is_finite() && n.abs() <= 65536.)
            || mods & !127 != 0
            || ![1, 2, 8, 16, 32, 64, 128, 65536].contains(&kind)
        {
            return Err("invalid native mouse values".into());
        }
        Ok(Self {
            x,
            y,
            wheel_y,
            mods,
            kind,
        })
    }
}
fn target(s: &Snapshot) -> Target {
    Target {
        key: s.key,
        generation: s.generation,
    }
}
fn label(name: &str) -> String {
    let mut text = name.replace('_', " ");
    if let Some(c) = text.get_mut(0..1) {
        c.make_ascii_uppercase();
    }
    text
}
fn number(n: f64) -> String {
    if n == n.round() {
        format!("{n:.0}")
    } else if n.abs() < 1. {
        format!("{n:.3}")
    } else {
        format!("{n:.2}")
    }
}
fn rect(ops: &mut Vec<Value>, r: Rect, color: [u8; 3], radius: f64) {
    ops.push(
        json!({"kind":"roundrect","x":r.x,"y":r.y,"w":r.w,"h":r.h,"radius":radius,"color":color}),
    );
}
fn text(
    ops: &mut Vec<Value>,
    x: f64,
    y: f64,
    width: f64,
    size: f64,
    color: [u8; 3],
    s: impl Into<String>,
) {
    ops.push(json!({"kind":"text","x":x,"y":y,"w":width.max(1.),"size":size,"color":color,"text":s.into()}));
}
fn button(
    ops: &mut Vec<Value>,
    regions: &mut Vec<Region>,
    r: Rect,
    title: &str,
    hit: Hit,
    enabled: bool,
    active: bool,
) {
    rect(
        ops,
        r,
        if active { [34, 95, 107] } else { [40, 47, 58] },
        6.,
    );
    text(
        ops,
        r.x + 10.,
        r.y + r.h / 2. + 4.5,
        r.w - 18.,
        13.,
        if enabled {
            [226, 233, 241]
        } else {
            [105, 115, 128]
        },
        title,
    );
    if enabled {
        regions.push(Region {
            rect: r,
            label: title.into(),
            hit,
        });
    }
}
fn can_apply(s: &Snapshot, document: &settings::Document) -> bool {
    if !s.editable || document.effects.len() > usize::from(s.slots) {
        return false;
    }
    let counts = |d: &settings::Document| {
        let mut m = BTreeMap::<u8, usize>::new();
        for e in &d.effects {
            *m.entry(e.type_id).or_default() += 1;
        }
        m
    };
    let old = counts(&s.desired);
    counts(document).into_iter().all(|(t, n)| {
        n.saturating_sub(*old.get(&t).unwrap_or(&0)) * usize::from(s.key.width)
            <= usize::from(*s.available.get(&t).unwrap_or(&0))
    })
}
fn add(s: &Snapshot, tid: u8) -> Result<settings::Document, String> {
    let e = effect(tid)?["starting_effect"].clone();
    let doc = json!({"VERSION":"antelopecontrol.afx-chain/1","effects":[e]});
    let mut added = settings::decode_native(&doc, 4)?.effects.remove(0);
    // Native loading is explicit. The starting recipe's enable is preserved.
    added.enabled = true;
    let mut next = s.desired.clone();
    let slot = (0..s.slots)
        .find(|n| {
            !next
                .effects
                .iter()
                .zip(&next.slots)
                .any(|(e, slot)| e.type_id == tid && slot == n)
        })
        .ok_or("no automation slot available")?;
    next.effects.push(added);
    next.slots.push(slot);
    if !can_apply(s, &next) {
        return Err("processor is unavailable or the chain is full".into());
    }
    Ok(next)
}
fn preset(s: &Snapshot, index: usize) -> Result<settings::Document, String> {
    let source = data()?["presets"]
        .as_array()
        .and_then(|v| v.get(index))
        .ok_or("unknown factory preset")?;
    let doc = settings::decode(&source["document"], s.slots)?;
    if !can_apply(s, &doc) {
        return Err("factory preset exceeds current processing availability".into());
    }
    Ok(doc)
}
fn param_frame(s: &Snapshot, slot: usize, index: usize, value: f64) -> Result<Vec<u8>, String> {
    let e = s
        .desired
        .effects
        .get(slot)
        .ok_or("processor is no longer loaded")?;
    let mapping = effect(e.type_id)?;
    let c = mapping["controls"]
        .as_array()
        .and_then(|v| v.get(index))
        .ok_or("unknown editor control")?;
    let low = c["minimum"].as_f64().ok_or("invalid control minimum")?;
    let high = c["maximum"].as_f64().ok_or("invalid control maximum")?;
    let value = (value.clamp(low, high) - low) / (high - low);
    let name = format!(
        "{}#{}#{}#{index}",
        mapping["name"]
            .as_str()
            .ok_or("effect name missing")?
            .replace(' ', ""),
        s.desired.slots[slot],
        c["name"]
            .as_str()
            .ok_or("control name missing")?
            .replace(' ', "")
    );
    let bytes = serde_json::to_vec(&json!({"type":"value_from_daw","name":name,"value":value}))
        .map_err(|e| e.to_string())?;
    let mut f = (bytes.len() as u32).to_le_bytes().to_vec();
    f.push(32);
    f.extend(bytes);
    Ok(f)
}
fn control_indices(e: &settings::Effect) -> Result<Vec<usize>, String> {
    let mapping = effect(e.type_id)?;
    let controls = mapping["controls"].as_array().ok_or("missing controls")?;
    if e.type_id != 3 {
        return Ok((0..controls.len()).collect());
    }
    let model = e.config["model"].as_u64().ok_or("amp model unavailable")? as usize;
    let models = data()?["amp_models"]
        .as_array()
        .ok_or("missing amp models")?;
    let entry = models.get(model).ok_or("unknown amp model")?;
    let offset: usize = models[..model]
        .iter()
        .map(|m| m["controls"].as_array().map_or(0, Vec::len))
        .sum();
    let count = entry["controls"]
        .as_array()
        .ok_or("amp controls unavailable")?
        .len();
    let mut out: Vec<_> = (offset..offset + count).collect();
    out.push(67 + model);
    Ok(out)
}
impl Editor {
    pub fn draw(&mut self, s: &Snapshot) -> Result<Graph, String> {
        if s.desired.effects.len() != s.desired.slots.len() || !(1..=4).contains(&s.slots) {
            return Err("invalid native editor state".into());
        }
        self.selected = self.selected.min(s.desired.effects.len().saturating_sub(1));
        let mut ops =
            vec![json!({"kind":"rect","x":0,"y":0,"w":WIDTH,"h":HEIGHT,"color":[21,25,32]})];
        let mut regions = Vec::new();
        text(
            &mut ops,
            24.,
            33.,
            440.,
            22.,
            [235, 240, 247],
            "AntelopeControl",
        );
        text(
            &mut ops,
            665.,
            31.,
            310.,
            14.,
            [154, 172, 193],
            format!(
                "AFX2DAW {}  ·  {}",
                s.key.master - 3,
                if s.key.width == 2 { "Stereo" } else { "Mono" }
            ),
        );
        let ready = s.phase == "ready";
        rect(
            &mut ops,
            Rect {
                x: 0.,
                y: 48.,
                w: 1000.,
                h: 28.,
            },
            if s.error.is_some() {
                [85, 36, 44]
            } else if ready {
                [25, 53, 54]
            } else {
                [76, 59, 28]
            },
            0.,
        );
        let status = if s.error.is_some() {
            "Could not apply. Saved settings are retained.".to_string()
        } else if ready {
            if s.hardware {
                "Ready · hardware state confirmed"
            } else {
                "Ready · simulated state confirmed"
            }
            .to_string()
        } else {
            "Applying changes · showing saved target values".to_string()
        };
        text(
            &mut ops,
            24.,
            67.,
            940.,
            12.,
            [211, 225, 233],
            if s.hardware {
                status
            } else {
                format!("OFFLINE PREVIEW · {status}")
            },
        );
        let slot_width = (952. - 10. * f64::from(s.slots - 1)) / f64::from(s.slots);
        for i in 0..usize::from(s.slots) {
            let r = Rect {
                x: 24. + (slot_width + 10.) * i as f64,
                y: 90.,
                w: slot_width,
                h: 58.,
            };
            let name = s
                .desired
                .effects
                .get(i)
                .map(|e| {
                    effect(e.type_id).and_then(|m| {
                        m["name"]
                            .as_str()
                            .map(str::to_string)
                            .ok_or("missing name".into())
                    })
                })
                .transpose()?
                .unwrap_or("+ Add effect".into());
            button(
                &mut ops,
                &mut regions,
                r,
                &format!("{}  {name}", i + 1),
                if i < s.desired.effects.len() {
                    Hit::Select(i)
                } else {
                    Hit::Library(false)
                },
                s.editable || i < s.desired.effects.len(),
                i == self.selected && i < s.desired.effects.len(),
            );
        }
        button(
            &mut ops,
            &mut regions,
            Rect {
                x: 24.,
                y: 162.,
                w: 136.,
                h: 30.,
            },
            "Effects +",
            Hit::Library(false),
            true,
            false,
        );
        button(
            &mut ops,
            &mut regions,
            Rect {
                x: 172.,
                y: 162.,
                w: 168.,
                h: 30.,
            },
            "Factory presets",
            Hit::Library(true),
            true,
            false,
        );
        if let Some(e) = s.desired.effects.get(self.selected) {
            let mapping = effect(e.type_id)?;
            text(
                &mut ops,
                24.,
                224.,
                510.,
                19.,
                [233, 239, 246],
                mapping["name"].as_str().unwrap_or("Processor"),
            );
            button(
                &mut ops,
                &mut regions,
                Rect {
                    x: 668.,
                    y: 202.,
                    w: 76.,
                    h: 28.,
                },
                "Left",
                Hit::Move(self.selected, -1),
                s.editable && self.selected > 0,
                false,
            );
            button(
                &mut ops,
                &mut regions,
                Rect {
                    x: 752.,
                    y: 202.,
                    w: 76.,
                    h: 28.,
                },
                "Right",
                Hit::Move(self.selected, 1),
                s.editable && self.selected + 1 < s.desired.effects.len(),
                false,
            );
            button(
                &mut ops,
                &mut regions,
                Rect {
                    x: 840.,
                    y: 202.,
                    w: 136.,
                    h: 28.,
                },
                "Remove",
                Hit::Remove(self.selected),
                s.editable,
                false,
            );
            let mut rows: Vec<Hit> = control_indices(e)?
                .into_iter()
                .map(|index| Hit::Parameter {
                    slot: self.selected,
                    index,
                })
                .collect();
            if e.type_id == 1 {
                rows.extend([0, 4].map(|b| Hit::Extra {
                    slot: self.selected,
                    name: format!("filter_{b}"),
                }));
            }
            if e.type_id == 2 {
                rows.push(Hit::Extra {
                    slot: self.selected,
                    name: "taw".into(),
                });
            }
            if e.type_id == 3 {
                rows.insert(
                    0,
                    Hit::Extra {
                        slot: self.selected,
                        name: "model".into(),
                    },
                );
            }
            if e.type_id == 4 {
                for name in [
                    "cab_model",
                    "mic_a_model",
                    "mic_b_model",
                    "mic_a_spkr",
                    "mic_b_spkr",
                    "mic_a_phase_inv",
                    "mic_a_x",
                    "mic_a_y",
                    "mic_a_dist",
                    "mic_b_x",
                    "mic_b_y",
                    "mic_b_dist",
                ] {
                    rows.push(Hit::Extra {
                        slot: self.selected,
                        name: name.into(),
                    });
                }
            }
            let pages = rows.len().div_ceil(PER_PAGE).max(1);
            self.page = self.page.min(pages - 1);
            for (n, hit) in rows
                .iter()
                .skip(self.page * PER_PAGE)
                .take(PER_PAGE)
                .enumerate()
            {
                let r = Rect {
                    x: 24. + n as f64 % 3. * 324.,
                    y: 242. + (n / 3) as f64 * 60.,
                    w: 304.,
                    h: 54.,
                };
                rect(&mut ops, r, [29, 35, 45], 6.);
                let (title, value, low, high, enabled) = match hit {
                    Hit::Parameter { index, .. } => {
                        let c = &mapping["controls"][*index];
                        let v = automation::observed_ui_value(e, *index)?
                            .ok_or("hidden model control in editor")?;
                        let mut name = label(c["name"].as_str().unwrap_or("Value"));
                        if let Some(b) = c["band"].as_u64() {
                            name = format!("Band {} · {name}", b + 1)
                        }
                        let disabled = e.type_id == 1
                            && c["name"] == "gain"
                            && c["band"].as_u64().is_some_and(|b| {
                                [3, 4].contains(
                                    &e.config["biquads"][b as usize]["ftype"]
                                        .as_i64()
                                        .unwrap_or(2),
                                )
                            });
                        (
                            name,
                            v,
                            c["minimum"].as_f64().unwrap(),
                            c["maximum"].as_f64().unwrap(),
                            s.editable && !disabled,
                        )
                    }
                    Hit::Extra { name, .. } if name == "taw" => {
                        let choices = data()?["powerffc_taw_choices"]
                            .as_array()
                            .ok_or("missing detector choices")?;
                        let index = choices.iter().position(|c| c["value"] == e.config["taw"]);
                        (
                            "Detector".into(),
                            index.unwrap_or(0) as f64,
                            0.,
                            5.,
                            s.editable,
                        )
                    }
                    Hit::Extra { name, .. } if name == "model" => (
                        "Amp model".into(),
                        e.config["model"].as_f64().unwrap_or(0.),
                        0.,
                        10.,
                        s.editable,
                    ),
                    Hit::Extra { name, .. } if name.starts_with("filter_") => {
                        let band = name[7..].parse::<usize>().map_err(|e| e.to_string())?;
                        (
                            format!("Band {} · filter", band + 1),
                            e.config["biquads"][band]["ftype"].as_f64().unwrap_or(0.),
                            0.,
                            4.,
                            s.editable,
                        )
                    }
                    Hit::Extra { name, .. } => {
                        let field = if name == "cab_model" { "model" } else { name };
                        let definition = ac_device::afx_config::cabinet::FIELDS
                            .iter()
                            .find(|f| f.0 == field)
                            .ok_or("missing cabinet definition")?;
                        (
                            if name == "cab_model" {
                                "Cabinet model".into()
                            } else {
                                label(name)
                            },
                            e.config[field].as_f64().ok_or("missing cabinet setting")?,
                            definition.2,
                            definition.3,
                            s.editable,
                        )
                    }
                    _ => return Err("invalid control row".into()),
                };
                if matches!(hit,Hit::Extra{name,..} if name=="model" || name.starts_with("filter_"))
                {
                    text(
                        &mut ops,
                        r.x + 12.,
                        r.y + 17.,
                        280.,
                        12.,
                        [181, 193, 208],
                        &title,
                    );
                    let shown = if matches!(hit,Hit::Extra{name,..} if name=="model") {
                        data()?["amp_models"][value as usize]["name"]
                            .as_str()
                            .unwrap_or("Unknown")
                            .to_string()
                    } else {
                        match value as i64 {
                            0 => "Low shelf",
                            1 => "High shelf",
                            3 => "Low pass",
                            4 => "High pass",
                            _ => "Peak",
                        }
                        .to_string()
                    };
                    text(
                        &mut ops,
                        r.x + 12.,
                        r.y + 42.,
                        260.,
                        14.,
                        if enabled {
                            [111, 223, 221]
                        } else {
                            [113, 124, 137]
                        },
                        shown,
                    );
                    if enabled {
                        regions.push(Region {
                            rect: r,
                            label: title,
                            hit: hit.clone(),
                        })
                    }
                    continue;
                }
                text(
                    &mut ops,
                    r.x + 12.,
                    r.y + 17.,
                    190.,
                    12.,
                    [181, 193, 208],
                    &title,
                );
                let shown = if matches!(hit,Hit::Extra{name,..} if name=="model") {
                    data()?["amp_models"][value as usize]["name"]
                        .as_str()
                        .unwrap_or("Unknown")
                        .to_string()
                } else if matches!(hit,Hit::Extra{name,..} if name.starts_with("filter_")) {
                    match value as i64 {
                        0 => "Low shelf",
                        1 => "High shelf",
                        3 => "Low pass",
                        4 => "High pass",
                        _ => "Peak",
                    }
                    .into()
                } else if matches!(hit,Hit::Extra{name,..} if name=="taw") {
                    data()?["powerffc_taw_choices"][value as usize]["name"]
                        .as_str()
                        .unwrap_or("Unknown")
                        .to_string()
                } else {
                    number(value)
                };
                text(
                    &mut ops,
                    r.x + 185.,
                    r.y + 17.,
                    107.,
                    12.,
                    if enabled {
                        [111, 223, 221]
                    } else {
                        [113, 124, 137]
                    },
                    shown,
                );
                rect(
                    &mut ops,
                    Rect {
                        x: r.x + 12.,
                        y: r.y + 29.,
                        w: 280.,
                        h: 5.,
                    },
                    [51, 61, 75],
                    2.,
                );
                rect(
                    &mut ops,
                    Rect {
                        x: r.x + 12.,
                        y: r.y + 29.,
                        w: 280. * ((value - low) / (high - low)).clamp(0., 1.),
                        h: 5.,
                    },
                    if enabled {
                        [58, 170, 177]
                    } else {
                        [80, 94, 108]
                    },
                    2.,
                );
                text(
                    &mut ops,
                    r.x + 12.,
                    r.y + 49.,
                    80.,
                    9.,
                    [110, 125, 143],
                    number(low),
                );
                text(
                    &mut ops,
                    r.x + 230.,
                    r.y + 49.,
                    62.,
                    9.,
                    [110, 125, 143],
                    number(high),
                );
                if enabled {
                    regions.push(Region {
                        rect: r,
                        label: title,
                        hit: hit.clone(),
                    })
                }
            }
            button(
                &mut ops,
                &mut regions,
                Rect {
                    x: 24.,
                    y: 614.,
                    w: 88.,
                    h: 28.,
                },
                "Previous",
                Hit::Page(-1),
                self.page > 0,
                false,
            );
            text(
                &mut ops,
                130.,
                633.,
                150.,
                12.,
                [157, 175, 195],
                format!("Page {} / {pages}", self.page + 1),
            );
            button(
                &mut ops,
                &mut regions,
                Rect {
                    x: 286.,
                    y: 614.,
                    w: 76.,
                    h: 28.,
                },
                "Next",
                Hit::Page(1),
                self.page + 1 < pages,
                false,
            );
        } else {
            text(
                &mut ops,
                24.,
                256.,
                940.,
                19.,
                [182, 197, 214],
                "Add an effect or choose a factory preset to start.",
            );
        }
        if let Some(message) = &self.message {
            text(&mut ops, 382., 633., 590., 12., [241, 187, 123], message);
        }
        text(&mut ops,24.,666.,950.,11.,[123,143,166],"Drag a control or use the mouse wheel. Shift gives fine steps. Double-click restores its starting value.");
        if let Some(overlay) = &self.overlay {
            self.draw_overlay(s, overlay, &mut ops, &mut regions)?;
        }
        Ok(Graph {
            target: target(s),
            layout: layout(s),
            view_revision: self.view_revision,
            display: json!({"width":WIDTH,"height":HEIGHT,"ops":ops}),
            regions,
        })
    }
    fn draw_overlay(
        &self,
        s: &Snapshot,
        overlay: &Overlay,
        ops: &mut Vec<Value>,
        regions: &mut Vec<Region>,
    ) -> Result<(), String> {
        regions.clear();
        rect(
            ops,
            Rect {
                x: 12.,
                y: 152.,
                w: 976.,
                h: 494.,
            },
            [16, 20, 27],
            9.,
        );
        match overlay {
            Overlay::Models => {
                text(
                    ops,
                    30.,
                    181.,
                    700.,
                    18.,
                    [232, 239, 247],
                    "Choose amplifier model",
                );
                for (i, m) in data()?["amp_models"]
                    .as_array()
                    .ok_or("missing models")?
                    .iter()
                    .enumerate()
                {
                    button(
                        ops,
                        regions,
                        Rect {
                            x: 30. + (i % 2) as f64 * 476.,
                            y: 202. + (i / 2) as f64 * 56.,
                            w: 458.,
                            h: 44.,
                        },
                        m["name"].as_str().unwrap_or("Model"),
                        Hit::Model(i as u8),
                        s.editable,
                        false,
                    )
                }
            }
            Overlay::Library { presets, page } => {
                let list = data()?[if *presets { "presets" } else { "effects" }]
                    .as_array()
                    .ok_or("missing library")?;
                let pages = list.len().div_ceil(12);
                let page = (*page).min(pages - 1);
                text(
                    ops,
                    30.,
                    181.,
                    700.,
                    18.,
                    [232, 239, 247],
                    if *presets {
                        "Factory presets"
                    } else {
                        "Effects"
                    },
                );
                for (i, e) in list.iter().enumerate().skip(page * 12).take(12) {
                    let n = i - page * 12;
                    let enabled = if *presets {
                        preset(s, i).is_ok()
                    } else {
                        add(s, e["type_id"].as_u64().unwrap_or(0) as u8).is_ok()
                    };
                    button(
                        ops,
                        regions,
                        Rect {
                            x: 30. + (n % 2) as f64 * 476.,
                            y: 202. + (n / 2) as f64 * 56.,
                            w: 458.,
                            h: 44.,
                        },
                        e["name"].as_str().unwrap_or("Effect"),
                        Hit::Pick(i),
                        enabled,
                        false,
                    );
                }
                button(
                    ops,
                    regions,
                    Rect {
                        x: 30.,
                        y: 602.,
                        w: 90.,
                        h: 28.,
                    },
                    "Previous",
                    Hit::Page(-1),
                    page > 0,
                    false,
                );
                text(
                    ops,
                    140.,
                    621.,
                    160.,
                    12.,
                    [166, 184, 205],
                    format!("Page {} / {pages}", page + 1),
                );
                button(
                    ops,
                    regions,
                    Rect {
                        x: 310.,
                        y: 602.,
                        w: 76.,
                        h: 28.,
                    },
                    "Next",
                    Hit::Page(1),
                    page + 1 < pages,
                    false,
                );
            }
        }
        button(
            ops,
            regions,
            Rect {
                x: 884.,
                y: 160.,
                w: 86.,
                h: 28.,
            },
            "Close",
            Hit::Library(false),
            true,
            true,
        );
        Ok(())
    }
    pub fn mouse(
        &mut self,
        s: &Snapshot,
        graph: &Graph,
        frame: &[u8],
    ) -> Result<Option<Action>, String> {
        let m = Mouse::decode(frame)?;
        if graph.target != target(s)
            || graph.layout != layout(s)
            || graph.view_revision != self.view_revision
        {
            self.gesture = None;
            return Err("editor changed; wait for its current image".into());
        }
        if m.kind == 65536 || m.kind == 1 {
            return Ok(None);
        }
        if m.kind == 2 {
            self.gesture = None;
            return Ok(None);
        }
        let region = graph
            .regions
            .iter()
            .find(|r| r.rect.contains(m.x, m.y))
            .cloned();
        if m.kind == 16 && m.mods & 16 != 0 {
            if let Some(r) = region {
                self.gesture = Some(Gesture {
                    target: graph.target,
                    hit: r.hit.clone(),
                    rect: r.rect,
                });
                if matches!(r.hit, Hit::Parameter { .. } | Hit::Extra { .. }) {
                    return self.change(s, &r.hit, r.rect, &m, false);
                }
            }
            return Ok(None);
        }
        if m.kind == 8 && m.mods & 16 != 0 {
            if let Some(g) = self.gesture.clone() {
                if g.target == target(s)
                    && matches!(g.hit, Hit::Parameter { .. } | Hit::Extra { .. })
                {
                    return self.change(s, &g.hit, g.rect, &m, false);
                }
            }
            return Ok(None);
        }
        if m.kind == 128 || m.kind == 64 {
            if let Some(r) = region {
                if matches!(r.hit, Hit::Parameter { .. } | Hit::Extra { .. }) {
                    return self.change(s, &r.hit, r.rect, &m, m.kind == 64);
                }
            }
            return Ok(None);
        }
        if m.kind != 32 {
            return Ok(None);
        }
        let Some(g) = self.gesture.take() else {
            return Ok(None);
        };
        if g.target != target(s) || !g.rect.contains(m.x, m.y) {
            return Ok(None);
        }
        if matches!(g.hit, Hit::Parameter { .. }) {
            return Ok(None);
        }
        self.view_revision = self
            .view_revision
            .checked_add(1)
            .ok_or("editor revision exhausted")?;
        match g.hit {
            Hit::Select(i) => {
                self.selected = i;
                self.page = 0;
            }
            Hit::Library(presets) => {
                self.overlay = if self.overlay.is_some() {
                    None
                } else {
                    Some(Overlay::Library { presets, page: 0 })
                };
            }
            Hit::Page(delta) => {
                if let Some(Overlay::Library { page, .. }) = &mut self.overlay {
                    *page = page.saturating_add_signed(delta as isize)
                } else {
                    self.page = self.page.saturating_add_signed(delta as isize)
                }
            }
            Hit::Pick(i) => {
                let doc = if let Some(Overlay::Library { presets: true, .. }) = self.overlay {
                    preset(s, i)?
                } else {
                    add(
                        s,
                        data()?["effects"][i]["type_id"]
                            .as_u64()
                            .ok_or("effect type missing")? as u8,
                    )?
                };
                self.overlay = None;
                self.page = 0;
                return Ok(Some(Action::Replace {
                    target: target(s),
                    document: doc,
                }));
            }
            Hit::Model(model) => {
                self.overlay = None;
                let e = s
                    .desired
                    .effects
                    .get(self.selected)
                    .ok_or("selected amp disappeared")?;
                return Ok(Some(Action::Field {
                    target: target(s),
                    slot: self.selected as u8,
                    type_id: e.type_id,
                    edit: NativeParameterEdit::AmpModel { model },
                }));
            }
            Hit::Remove(slot) => {
                let mut doc = s.desired.clone();
                doc.effects.remove(slot);
                doc.slots.remove(slot);
                return Ok(Some(Action::Rack {
                    target: target(s),
                    edit: AfxRackEdit::Remove { slot: slot as u8 },
                    document: doc,
                }));
            }
            Hit::Move(slot, delta) => {
                let to = slot
                    .checked_add_signed(delta as isize)
                    .filter(|n| *n < s.desired.effects.len())
                    .ok_or("invalid processor move")?;
                let mut doc = s.desired.clone();
                let e = doc.effects.remove(slot);
                let assigned = doc.slots.remove(slot);
                doc.effects.insert(to, e);
                doc.slots.insert(to, assigned);
                self.selected = to;
                return Ok(Some(Action::Rack {
                    target: target(s),
                    edit: AfxRackEdit::Move {
                        from: slot as u8,
                        to: to as u8,
                    },
                    document: doc,
                }));
            }
            Hit::Extra { name, .. } if name == "model" => self.overlay = Some(Overlay::Models),
            _ => {}
        }
        Ok(None)
    }
    fn change(
        &mut self,
        s: &Snapshot,
        hit: &Hit,
        r: Rect,
        m: &Mouse,
        reset: bool,
    ) -> Result<Option<Action>, String> {
        if !s.editable {
            return Ok(None);
        }
        match hit {
            Hit::Parameter { slot, index } => {
                let e = &s.desired.effects[*slot];
                let mapping = effect(e.type_id)?;
                let c = &mapping["controls"][*index];
                let lo = c["minimum"].as_f64().unwrap();
                let hi = c["maximum"].as_f64().unwrap();
                let current = automation::observed_ui_value(e, *index)?.ok_or("hidden control")?;
                if m.kind == 16 && hi - lo != 1. && !(m.y >= r.y + 22. && m.y <= r.y + 41.) {
                    return Ok(None);
                }
                let value = if reset {
                    mapping["initial_values"][*index]
                        .as_f64()
                        .ok_or("missing initial value")?
                } else if m.kind == 128 {
                    current
                        + m.wheel_y.signum()
                            * if m.mods & 3 != 0 {
                                1.
                            } else {
                                ((hi - lo) / 100.).max(1.)
                            }
                } else if hi - lo == 1. {
                    if m.kind == 16 {
                        1. - current
                    } else {
                        return Ok(None);
                    }
                } else {
                    lo + ((m.x - r.x - 12.) / 280.).clamp(0., 1.) * (hi - lo)
                };
                Ok(Some(Action::Parameter {
                    target: target(s),
                    frame: param_frame(s, *slot, *index, value)?,
                }))
            }
            Hit::Extra { name, .. } if name == "model" => Ok(None),
            Hit::Extra { slot, name } => {
                let e = &s.desired.effects[*slot];
                let edit = if name == "taw" {
                    let choices = data()?["powerffc_taw_choices"]
                        .as_array()
                        .ok_or("missing detector choices")?;
                    let current = choices
                        .iter()
                        .position(|c| c["value"] == e.config["taw"])
                        .unwrap_or(0) as f64;
                    if m.kind == 16 && !(m.y >= r.y + 22. && m.y <= r.y + 41.) {
                        return Ok(None);
                    }
                    let index = if reset {
                        0.
                    } else if m.kind == 128 {
                        current + m.wheel_y.signum()
                    } else {
                        ((m.x - r.x - 12.) / 280.).clamp(0., 1.) * 5.
                    };
                    NativeParameterEdit::CompressorTaw {
                        value: choices[index.round_ties_even().clamp(0., 5.) as usize]["value"]
                            .as_u64()
                            .ok_or("invalid detector choice")?
                            as u16,
                    }
                } else if let Some(band_text) = name.strip_prefix("filter_") {
                    if m.kind != 16 && m.kind != 64 {
                        return Ok(None);
                    }
                    let band = band_text.parse::<u8>().map_err(|e| e.to_string())?;
                    let normal = if band == 0 { 0 } else { 1 };
                    let cut = if band == 0 { 4 } else { 3 };
                    let old = e.config["biquads"][usize::from(band)]["ftype"].as_u64();
                    let filter = if reset {
                        normal
                    } else if old == Some(u64::from(normal)) {
                        cut
                    } else {
                        normal
                    };
                    NativeParameterEdit::EqFilter { band, filter }
                } else if [
                    "cab_model",
                    "mic_a_model",
                    "mic_b_model",
                    "mic_a_spkr",
                    "mic_b_spkr",
                    "mic_a_phase_inv",
                ]
                .contains(&name.as_str())
                {
                    let field = if name == "cab_model" {
                        "model"
                    } else {
                        name.as_str()
                    };
                    let definition = ac_device::afx_config::cabinet::FIELDS
                        .iter()
                        .find(|f| f.0 == field)
                        .ok_or("unknown cabinet choice")?;
                    let current = e.config[field].as_f64().ok_or("missing cabinet choice")?;
                    if m.kind == 16 && definition.3 > 1. && !(m.y >= r.y + 22. && m.y <= r.y + 41.)
                    {
                        return Ok(None);
                    }
                    let value = if reset {
                        effect(4)?["starting_effect"]["config"][field]
                            .as_f64()
                            .ok_or("cabinet default missing")?
                    } else if m.kind == 128 {
                        current + m.wheel_y.signum()
                    } else if definition.3 == 1. {
                        if m.kind != 16 {
                            return Ok(None);
                        }
                        1. - current
                    } else {
                        ((m.x - r.x - 12.) / 280.).clamp(0., 1.) * definition.3
                    };
                    NativeParameterEdit::CabinetChoice {
                        field: field.into(),
                        value: value.round_ties_even().clamp(0., definition.3) as u8,
                    }
                } else {
                    if m.kind == 16 && !(m.y >= r.y + 22. && m.y <= r.y + 41.) {
                        return Ok(None);
                    }
                    let current = e.config[name].as_f64().ok_or("missing position")?;
                    let value = if reset {
                        effect(e.type_id)?["starting_effect"]["config"][name]
                            .as_f64()
                            .ok_or("missing position default")?
                    } else if m.kind == 128 {
                        (current + m.wheel_y.signum() * if m.mods & 3 != 0 { 0.001 } else { 0.01 })
                            .clamp(0., 1.)
                    } else {
                        ((m.x - r.x - 12.) / 280.).clamp(0., 1.)
                    };
                    NativeParameterEdit::CabinetPosition {
                        coordinate: name.clone(),
                        value,
                    }
                };
                Ok(Some(Action::Field {
                    target: target(s),
                    slot: *slot as u8,
                    type_id: e.type_id,
                    edit,
                }))
            }
            _ => Ok(None),
        }
    }
}

fn layout(s: &Snapshot) -> Value {
    json!({"editable":s.editable,"effects":s.desired.effects.iter().zip(&s.desired.slots).map(|(e,slot)|json!({"type_id":e.type_id,"slot":slot,"model":if e.type_id==3 {e.config.get("model")} else {None},"filters":e.config.get("biquads").and_then(Value::as_array).map(|b|b.iter().map(|v|v["ftype"].clone()).collect::<Vec<_>>())})).collect::<Vec<_>>()})
}

pub(super) fn parameter_limits(tid: u8, index: usize) -> Result<(f64, f64), String> {
    let c = effect(tid)?["controls"]
        .as_array()
        .and_then(|v| v.get(index))
        .ok_or("unknown control limits")?;
    Ok((
        c["minimum"].as_f64().ok_or("minimum unavailable")?,
        c["maximum"].as_f64().ok_or("maximum unavailable")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn snapshot(tid: Option<u8>) -> Snapshot {
        let doc=tid.map(|t|settings::decode_native(&json!({"VERSION":"antelopecontrol.afx-chain/1","effects":[effect(t).unwrap()["starting_effect"].clone()],"daw_slots":[0]}),4).unwrap()).unwrap_or(settings::Document {effects:vec![],slots:vec![]});
        Snapshot {
            key: ChannelKey {
                device_epoch: 7,
                lease_id: 1,
                master: 4,
                width: 2,
            },
            generation: 1,
            slots: 4,
            desired: doc.clone(),
            confirmed: doc,
            phase: "ready".into(),
            error: None,
            available: (1..=90).map(|t| (t, 16)).collect(),
            editable: true,
            hardware: false,
        }
    }
    fn mouse(x: f64, y: f64, kind: u32, mods: u32, wheel: f64) -> Vec<u8> {
        let mut frame = 24u32.to_le_bytes().to_vec();
        frame.push(1);
        for n in [x, y, 0., wheel] {
            frame.extend_from_slice(&(n as f32).to_le_bytes());
        }
        frame.extend_from_slice(&mods.to_le_bytes());
        frame.extend_from_slice(&kind.to_le_bytes());
        frame
    }
    fn click(editor: &mut Editor, s: &Snapshot, g: &Graph, hit: &Hit) -> Option<Action> {
        let r = &g.regions.iter().find(|r| &r.hit == hit).unwrap().rect;
        let x = r.x + r.w / 2.;
        let y = r.y + r.h / 2.;
        let first = editor.mouse(s, g, &mouse(x, y, 16, 16, 0.)).unwrap();
        let last = editor.mouse(s, g, &mouse(x, y, 32, 0, 0.)).unwrap();
        first.or(last)
    }
    #[test]
    fn every_stock_starting_recipe_and_factory_document_is_valid_and_available() {
        let s = snapshot(None);
        assert_eq!(data().unwrap()["effects"].as_array().unwrap().len(), 48);
        for e in data().unwrap()["effects"].as_array().unwrap() {
            let tid = e["type_id"].as_u64().unwrap() as u8;
            let doc = add(&s, tid).unwrap();
            assert_eq!(doc.effects[0].type_id, tid);
            assert_eq!(
                settings::decode_native(&settings::encode_native(&doc), 4).unwrap(),
                doc
            );
            let mut unavailable = s.clone();
            unavailable.available.insert(tid, 1);
            assert!(
                add(&unavailable, tid).is_err(),
                "stereo load needs two instances"
            );
        }
        assert_eq!(data().unwrap()["presets"].as_array().unwrap().len(), 24);
        for i in 0..24 {
            let doc = preset(&s, i).unwrap();
            assert_eq!(
                settings::decode_native(&settings::encode_native(&doc), 4).unwrap(),
                doc
            );
        }
    }
    #[test]
    fn all_489_stock_controls_have_visible_reachable_regions_in_the_correct_model() {
        let mut reached = BTreeSet::new();
        let catalog = Catalog::stock(4).unwrap();
        for entry in data().unwrap()["effects"].as_array().unwrap() {
            let tid = entry["type_id"].as_u64().unwrap() as u8;
            for model in 0..if tid == 3 { 11 } else { 1 } {
                let mut s = snapshot(Some(tid));
                if tid == 3 {
                    s.desired.effects[0].config["model"] = model.into();
                }
                let mut editor = Editor::default();
                for page in 0..8 {
                    editor.page = page;
                    let g = editor.draw(&s).unwrap();
                    for region in &g.regions {
                        assert!(
                            region.rect.x >= 0.
                                && region.rect.y >= 0.
                                && region.rect.x + region.rect.w <= 1000.
                                && region.rect.y + region.rect.h <= 680.
                        );
                        if let Hit::Parameter { slot, index } = region.hit {
                            if !reached.insert((tid, index)) {
                                continue;
                            }
                            let frame = param_frame(
                                &s,
                                slot,
                                index,
                                parameter_limits(tid, index).unwrap().1,
                            )
                            .unwrap();
                            let raw: Value = serde_json::from_slice(&frame[5..]).unwrap();
                            assert_eq!(raw["value"], 1.0);
                            let owner = Owner::new(7, 1, 4, 2).unwrap();
                            let mut session = Session::new(owner, catalog.clone());
                            session
                                .replace_bindings(
                                    owner,
                                    &[Binding {
                                        automation_idx: catalog.automation_index(tid).unwrap(),
                                        automation_slot: 0,
                                        physical_slot: 0,
                                        instance: 0,
                                    }],
                                )
                                .unwrap();
                            let Resolution::Value(action) =
                                session.resolve(owner, &frame).unwrap_or_else(|e| {
                                    panic!("type={tid} index={index} frame={raw}: {e}")
                                })
                            else {
                                panic!("unresolved visible control")
                            };
                            assert_eq!(action.local_index(), index);
                            assert!(
                                automation::project(&catalog, &action, &s.desired.effects[0])
                                    .is_ok()
                            );
                            reached.insert((tid, index));
                        }
                    }
                }
            }
        }
        let expected: usize = data().unwrap()["effects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["controls"].as_array().unwrap().len())
            .sum();
        assert_eq!(expected, 489);
        assert_eq!(reached.len(), expected);
    }
    #[test]
    fn strict_stock_mouse_envelope_and_modifiers_do_not_accept_qt_event_numbers() {
        let known = data().unwrap()["mouse"].as_object().unwrap();
        for (name, kind) in [
            ("enter", 1),
            ("leave", 2),
            ("drag", 8),
            ("down", 16),
            ("up", 32),
            ("doubleclick", 64),
            ("wheel", 128),
            ("repaint", 65536),
        ] {
            assert_eq!(known[name], kind);
            assert_eq!(
                Mouse::decode(&mouse(10., 20., kind as u32, 16, 1.))
                    .unwrap()
                    .kind,
                kind as u32
            );
        }
        for f in [
            mouse(f64::NAN, 0., 16, 16, 0.),
            mouse(0., 0., 4, 16, 0.),
            mouse(0., 0., 16, 128, 0.),
            vec![0; 29],
        ] {
            assert!(Mouse::decode(&f).is_err());
        }
        let mut s = snapshot(Some(46));
        let mut editor = Editor::default();
        let g = editor.draw(&s).unwrap();
        let r = g
            .regions
            .iter()
            .find(|r| r.hit == Hit::Parameter { slot: 0, index: 0 })
            .unwrap()
            .rect;
        assert!(editor
            .mouse(&s, &g, &mouse(r.x + 100., r.y + 30., 16, 32, 0.))
            .unwrap()
            .is_none());
        let Some(Action::Parameter { frame, .. }) = editor
            .mouse(&s, &g, &mouse(r.x + 152., r.y + 30., 16, 16, 0.))
            .unwrap()
        else {
            panic!("missing drag")
        };
        assert_eq!(
            serde_json::from_slice::<Value>(&frame[5..]).unwrap()["value"],
            0.5
        );
        s.generation += 1;
        assert!(editor.mouse(&s, &g, &mouse(r.x, r.y, 32, 0, 0.)).is_err());
    }
    #[test]
    fn changing_navigation_or_processor_layout_invalidates_old_pixels() {
        let mut s = snapshot(Some(3));
        let mut editor = Editor::default();
        let g = editor.draw(&s).unwrap();
        click(
            &mut editor,
            &s,
            &g,
            &Hit::Extra {
                slot: 0,
                name: "model".into(),
            },
        );
        assert!(editor.mouse(&s, &g, &mouse(30., 30., 16, 16, 0.)).is_err());
        let g = editor.draw(&s).unwrap();
        let action = click(&mut editor, &s, &g, &Hit::Model(6)).unwrap();
        assert!(matches!(
            action,
            Action::Field {
                edit: NativeParameterEdit::AmpModel { model: 6 },
                ..
            }
        ));
        let g = editor.draw(&s).unwrap();
        s.desired.effects[0].config["model"] = 6.into();
        assert!(editor.mouse(&s, &g, &mouse(30., 30., 16, 16, 0.)).is_err());
    }
    #[test]
    fn every_cabinet_field_is_editable_and_only_returns_typed_bounded_actions() {
        let s = snapshot(Some(4));
        let mut editor = Editor::default();
        let mut extras = BTreeSet::new();
        for page in 0..2 {
            editor.page = page;
            let g = editor.draw(&s).unwrap();
            for r in &g.regions {
                if let Hit::Extra { name, .. } = &r.hit {
                    extras.insert(name.clone());
                    let action = editor
                        .mouse(&s, &g, &mouse(r.rect.x + 150., r.rect.y + 30., 128, 0, 1.))
                        .unwrap()
                        .unwrap();
                    let Action::Field { type_id, edit, .. } = action else {
                        panic!("untyped cabinet edit")
                    };
                    assert_eq!(type_id, 4);
                    assert!(settings::apply_native_edit(&s.desired.effects[0], &edit).is_ok());
                }
            }
        }
        assert_eq!(extras.len(), 12);
    }
    #[test]
    fn pure_add_and_move_preserve_raw_eq_and_same_family_automation_assignments() {
        let mut s = snapshot(Some(1));
        s.desired.effects[0].config["biquads"][0]["freq"] = 900.into();
        let before = s.desired.effects[0].clone();
        let added = add(&s, 46).unwrap();
        assert_eq!(added.effects[0], before);
        s.desired = added;
        let mut editor = Editor::default();
        let g = editor.draw(&s).unwrap();
        let Action::Rack { document, edit, .. } =
            click(&mut editor, &s, &g, &Hit::Move(0, 1)).unwrap()
        else {
            panic!("no move")
        };
        assert_eq!(edit, AfxRackEdit::Move { from: 0, to: 1 });
        assert_eq!(document.effects[1], before);
        assert_eq!(document.slots, [0, 0]);
    }
}
