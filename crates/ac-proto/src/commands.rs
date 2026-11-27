//! High-level Discrete4 command helpers built on `Protocol`.

use crate::codec::{vals, ProtoError, Protocol};
use ac_schema::bitpack::Value;
use std::collections::BTreeMap;

impl Protocol {
    pub fn set_pre_gain(&self, channel_id: u8, gain_raw: i8) -> Result<Vec<u8>, ProtoError> {
        // channel id appears 1-based in UI logs (set_pre_gain (3, x) for ch3)
        self.encode_set_named(
            "set_pre_gain",
            &vals::map(&[
                ("id", vals::u(channel_id as u64)),
                ("gain", vals::i(gain_raw as i64)),
            ]),
        )
    }

    pub fn set_pre_phantom(&self, channel_id: u8, on: bool) -> Result<Vec<u8>, ProtoError> {
        self.encode_set_named(
            "set_pre_phantom",
            &vals::map(&[
                ("id", vals::u(channel_id as u64)),
                ("phantom", vals::u(on as u64)),
            ]),
        )
    }

    pub fn set_pre_phase_inv(&self, channel_id: u8, on: bool) -> Result<Vec<u8>, ProtoError> {
        self.encode_set_named(
            "set_pre_phase_inv",
            &vals::map(&[
                ("id", vals::u(channel_id as u64)),
                ("phase_inv", vals::u(on as u64)),
            ]),
        )
    }

    pub fn set_volume(&self, periph_id: u8, volume: u8) -> Result<Vec<u8>, ProtoError> {
        self.encode_set_named(
            "set_volume",
            &vals::map(&[
                ("id", vals::u(periph_id as u64)),
                ("volume", vals::u(volume as u64)),
            ]),
        )
    }

    pub fn set_dim(&self, periph_id: u8, dim: bool) -> Result<Vec<u8>, ProtoError> {
        self.encode_set_named(
            "set_dim",
            &vals::map(&[
                ("periph_id", vals::u(periph_id as u64)),
                ("dim", vals::u(dim as u64)),
            ]),
        )
    }

    pub fn set_mixer(
        &self,
        mixer_id: u8,
        channel: u8,
        level: u8,
        pan: u8,
        mute: bool,
        solo: bool,
    ) -> Result<Vec<u8>, ProtoError> {
        crate::addressing::MixerAddress::new(mixer_id, channel)
            .map_err(ProtoError::InvalidAddress)?;
        self.encode_set_named(
            "set_mixer",
            &vals::map(&[
                ("mixer_id", vals::u(mixer_id as u64)),
                ("channel", vals::u(channel as u64)),
                ("level", vals::u(level as u64)),
                ("pan", vals::u((pan & 0x3f) as u64)),
                ("mute", vals::u(mute as u64)),
                ("solo", vals::u(solo as u64)),
            ]),
        )
    }

    pub fn set_afx_bypass(
        &self,
        periph_id: u8,
        periph_type: u8,
        enabled: bool,
    ) -> Result<Vec<u8>, ProtoError> {
        self.encode_set_named(
            "set_afx_bypass",
            &vals::map(&[
                ("periph_id", vals::u(periph_id as u64)),
                ("periph_type", vals::u(periph_type as u64)),
                ("enabled", vals::u(enabled as u64)),
            ]),
        )
    }

    /// `bank_configs` is list of (in_periph_id, in_chann) pairs — 32 for set (schema),
    /// device get returns 64 slots.
    pub fn set_routing_bank(
        &self,
        bank_idx: u8,
        pairs: &[(u8, u8)],
    ) -> Result<Vec<u8>, ProtoError> {
        let mut arr = Vec::new();
        for i in 0..32 {
            let (p, c) = pairs.get(i).copied().unwrap_or((0, 0));
            arr.push(Value::Array(vec![vals::u(p as u64), vals::u(c as u64)]));
        }
        let mut map = BTreeMap::new();
        map.insert("bank_idx".into(), vals::u(bank_idx as u64));
        map.insert("bank_configs".into(), Value::Array(arr));
        self.encode_set_named("set_routing", &map)
    }

    pub fn get_routing_bank(&mut self, bank_idx: u8) -> Result<Vec<u8>, ProtoError> {
        self.encode_get_named("get_routing", Some(bank_idx))
    }

    pub fn get_mixer(&mut self, mixer_id: u8) -> Result<Vec<u8>, ProtoError> {
        self.encode_get_named("get_mixer", Some(mixer_id))
    }

    pub fn get_afx_strip_order(&mut self, strip: u8) -> Result<Vec<u8>, ProtoError> {
        self.encode_get_named("get_afx_strip_order", Some(strip))
    }

    pub fn get_afx_order(&mut self) -> Result<Vec<u8>, ProtoError> {
        self.encode_get_named("get_afx_order", None)
    }

    pub fn get_feature_mask(&mut self) -> Result<Vec<u8>, ProtoError> {
        self.encode_get_named("get_feature_mask", None)
    }
}
