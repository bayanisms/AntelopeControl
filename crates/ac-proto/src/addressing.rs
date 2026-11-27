//! Stock-confirmed Discrete4 addresses, independent of transport permission.
//! Validation/encoding never grants a capability or sends a hardware report.
use serde_json::Value;
use std::sync::OnceLock;

pub const MIXER_BANKS: usize = 4;
pub const MIXER_INPUTS: usize = 32;
pub const MIXER_RECORDS: usize = MIXER_INPUTS + 1;
pub const ROUTING_SET_ENTRIES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MixerAddress {
    pub bank: u8,
    pub record: u8,
}

impl MixerAddress {
    pub fn new(bank: u8, record: u8) -> Result<Self, String> {
        if usize::from(bank) >= MIXER_BANKS || usize::from(record) >= MIXER_RECORDS {
            return Err(format!(
                "invalid mixer address {bank}/{record}; banks 0..=3, records 0..=32 (0 is master)"
            ));
        }
        Ok(Self { bank, record })
    }

    pub fn input(bank: u8, input_index: u8) -> Result<Self, String> {
        if usize::from(input_index) >= MIXER_INPUTS {
            return Err("mixer input index must be 0..=31".into());
        }
        Self::new(bank, input_index + 1)
    }

    pub fn input_index(self) -> Option<u8> {
        self.record.checked_sub(1)
    }
}

fn routing() -> &'static Value {
    static MAP: OnceLock<Value> = OnceLock::new();
    MAP.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../devices/discrete4/routing_map_1.9.22.json"
        ))
        .expect("validated stock routing layout")
    })
}

pub fn routing_destination_width(bank: u8) -> Result<usize, String> {
    routing()["destination_groups"]
        .get(usize::from(bank))
        .and_then(|group| group["channels"].as_array())
        .map(Vec::len)
        .ok_or_else(|| format!("invalid routing bank {bank}; stock destination banks are 0..=13"))
}

pub fn validate_routing_bank(bank: u8, assignments: &[(u8, u8)]) -> Result<(), String> {
    let width = routing_destination_width(bank)?;
    if assignments.len() != ROUTING_SET_ENTRIES {
        return Err(format!(
            "routing bank must carry exactly 32 assignments, got {}",
            assignments.len()
        ));
    }
    for (index, &(peripheral, channel)) in assignments.iter().take(width).enumerate() {
        let valid = routing()["source_groups"]
            .get(usize::from(peripheral))
            .and_then(|group| group["channels"].get(usize::from(channel)))
            .is_some();
        if !valid {
            return Err(format!(
                "routing bank {bank} entry {index}: invalid source {peripheral}:{channel}"
            ));
        }
    }
    // Fixed-width SET tails have no configured destinations. Preserve caller
    // bytes; never fabricate/pad them or pretend a 64-record GET is a SET.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixer_master_and_all_32_inputs_have_distinct_wire_records() {
        for bank in 0..4 {
            assert_eq!(MixerAddress::new(bank, 0).unwrap().input_index(), None);
            for input in 0..32 {
                let address = MixerAddress::input(bank, input).unwrap();
                assert_eq!(address.record, input + 1);
                assert_eq!(address.input_index(), Some(input));
            }
        }
        for (bank, record) in [(4, 0), (0, 33), (255, 255)] {
            assert!(MixerAddress::new(bank, record).is_err());
        }
        assert!(MixerAddress::input(0, 32).is_err());
    }

    #[test]
    fn routing_has_14_banks_and_preserves_fixed_set_tails() {
        for bank in 0..14 {
            let width = routing_destination_width(bank).unwrap();
            let mut pairs = vec![(0, 0); 32];
            pairs[width..].fill((255, 254));
            assert!(validate_routing_bank(bank, &pairs).is_ok(), "bank {bank}");
            for count in [0, 31, 33, 64] {
                assert!(validate_routing_bank(bank, &vec![(0, 0); count]).is_err());
            }
            pairs[0] = (11, 3);
            assert!(validate_routing_bank(bank, &pairs).is_ok());
            for invalid in [(12, 0), (0, 4), (11, 4), (255, 0)] {
                pairs[0] = invalid;
                assert!(validate_routing_bank(bank, &pairs).is_err());
            }
        }
        for bank in [14, 255] {
            assert!(validate_routing_bank(bank, &[(0, 0); 32]).is_err());
        }
        assert_eq!(routing_destination_width(9).unwrap(), 4);
        assert_eq!(routing_destination_width(13).unwrap(), 32);
    }
}
