//! Stock packed-meter routing. No transport, state owner or hardware access.
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;

const KNOWN_TYPES: &[u8] = &[
    1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27,
    28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 41, 42, 43, 44, 45, 46, 47, 48, 50, 51, 63, 64,
    77,
];

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    input_channels: u8,
    daw_channels: u8,
    strips: Vec<Strip>,
    data_hex: String,
    #[serde(default = "yes")]
    created: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Strip {
    channel: u8,
    #[serde(default = "yes")]
    visible: bool,
    slots: Vec<Slot>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Slot {
    type_id: u8,
    inst: u8,
}

pub fn decode(input: Input) -> Result<Value, String> {
    if input.input_channels > 4 || ![0, 32].contains(&input.daw_channels) {
        return Err("profile exceeds the physical Discrete4 view layout".into());
    }
    if input.strips.len() != 36
        || input
            .strips
            .iter()
            .enumerate()
            .any(|(ch, s)| usize::from(s.channel) != ch || s.slots.len() != 4)
    {
        return Err("complete ordered 36-strip/four-slot topology required".into());
    }
    if input.data_hex.len() != 608 {
        return Err("exactly 304 schema payload bytes required".into());
    }
    let data = hex::decode(&input.data_hex).map_err(|_| "invalid meter payload hex")?;
    let mut records = vec![];
    let mut callbacks = vec![];
    let mut identities = BTreeSet::new();
    let mut offset = 0;
    if input.created {
        for strip in input.strips {
            let user = strip.channel < input.input_channels;
            let daw = strip.channel >= 4 && strip.channel < 4 + input.daw_channels;
            if !user && !daw {
                continue;
            }
            for (slot, effect) in strip.slots.into_iter().enumerate() {
                if effect.type_id == 0 {
                    continue;
                }
                if !KNOWN_TYPES.contains(&effect.type_id) {
                    return Err("unknown effect meter footprint; no partial mapping".into());
                }
                if !identities.insert((effect.type_id, effect.inst)) {
                    return Err("duplicate loaded identity; no partial mapping".into());
                }
                let pair = data
                    .get(offset..offset + 2)
                    .ok_or("meter payload exhausted")?;
                let displayed = strip.visible || daw;
                records.push(json!({"channel":strip.channel,"slot":slot,
                    "type_id":effect.type_id,"inst":effect.inst,"displayed":displayed,
                    "offset":offset,"peak_raw":pair[0],"gain_reduction_raw":pair[1]}));
                if displayed {
                    for (field, value) in [("peak_raw", pair[0]), ("gain_reduction_raw", pair[1])] {
                        callbacks.push(json!({"channel":strip.channel,"slot":slot,
                            "type_id":effect.type_id,"inst":effect.inst,"field":field,"value":value}));
                    }
                }
                offset += 2;
            }
        }
    }
    Ok(json!({"records":records,"consumed_bytes":offset,
        "unconsumed_hex":hex::encode(&data[offset..]),"original_callbacks":callbacks}))
}
