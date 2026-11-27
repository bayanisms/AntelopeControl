//! Typed metadata for epoch-scoped offline fixtures and the extracted stock menu.
//! UI manipulator ranges/names are not hardware parameter or licensing claims.
use super::wire;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(super) const MAX_CATALOG_BYTES: usize = 256 * 1024;
const MAX_PARAMETERS: usize = 4096;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    SplitInfo,
    AllParameters,
    DialogConf,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Origin {
    SyntheticOffline,
    // Callers may select the built-in catalog, but cannot label arbitrary
    // supplied parameters as verified stock metadata.
    #[serde(rename = "stock_static_1_9_22", skip_deserializing)]
    StockStatic1_9_22,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SplitInfo {
    comp_size: u16,
    comp_point: u16,
    afx_size: u16,
    afx_point: u16,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Parameter {
    name: String,
    index: u32,
    min_value: f64,
    max_value: f64,
    initial_value: f64,
    value: f64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Fixture {
    origin: Origin,
    split_info: SplitInfo,
    dialog_refresh: u8,
    parameters: Vec<Parameter>,
    #[serde(skip)]
    featured_slots: Option<u8>,
}

#[derive(Deserialize)]
struct Catalog {
    effects: Vec<Effect>,
}

#[derive(Deserialize)]
struct Effect {
    name: String,
    max_instances: u8,
    parameters: Vec<Definition>,
}

#[derive(Deserialize)]
struct Definition {
    name: String,
    min_value: f64,
    max_value: f64,
    initial_value: f64,
}

impl Fixture {
    /// Explicit offline profile only. Featured slots are runtime stock feature
    /// data; do not infer them from physical capacity or enable any transport.
    pub(super) fn stock(featured_slots: u8) -> Result<Self, String> {
        if !(1..=4).contains(&featured_slots) {
            return Err("stock metadata requires 1..=4 explicitly selected featured slots".into());
        }
        let catalog: Catalog = serde_json::from_str(include_str!(
            "../../../../devices/discrete4/fixtures/afx2daw_stock_catalog_1.9.22.json"
        ))
        .map_err(|error| error.to_string())?;
        let mut parameters = Vec::new();
        for effect in catalog.effects {
            for slot in 0..featured_slots.min(effect.max_instances) {
                for (local, definition) in effect.parameters.iter().enumerate() {
                    let normalized = (definition.initial_value - definition.min_value)
                        / (definition.max_value - definition.min_value);
                    parameters.push(Parameter {
                        name: format!("{}#{slot}#{}#{local}", effect.name, definition.name)
                            .replace(' ', ""),
                        index: parameters.len() as u32,
                        min_value: definition.min_value,
                        max_value: definition.max_value,
                        initial_value: normalized,
                        value: normalized,
                    });
                }
            }
        }
        parameters.push(Parameter {
            name: "Change".into(),
            index: parameters.len() as u32,
            min_value: 1.0,
            max_value: 100.0,
            initial_value: 0.001,
            value: 0.001,
        });
        let fixture = Self {
            origin: Origin::StockStatic1_9_22,
            split_info: SplitInfo {
                comp_size: 16,
                comp_point: 16,
                afx_size: 36,
                afx_point: 4,
            },
            dialog_refresh: 10,
            parameters,
            featured_slots: Some(featured_slots),
        };
        fixture.validate()?;
        Ok(fixture)
    }

    pub(super) fn origin_label(&self) -> &'static str {
        match self.origin {
            Origin::SyntheticOffline => "synthetic_offline",
            Origin::StockStatic1_9_22 => "stock_static_1_9_22",
        }
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        let split = &self.split_info;
        if !(1..=256).contains(&split.comp_size)
            || split.comp_point > split.comp_size
            || split.afx_size != 36
            || split.afx_point != 4
        {
            return Err("invalid offline Discrete4 fixed split metadata".into());
        }
        if self.parameters.is_empty() || self.parameters.len() > MAX_PARAMETERS {
            return Err("metadata catalog requires 1..=4096 parameters including Change".into());
        }
        let mut names = BTreeSet::new();
        for (index, parameter) in self.parameters.iter().enumerate() {
            if parameter.index as usize != index {
                return Err(
                    "metadata parameter indexes must be contiguous and ordered from zero".into(),
                );
            }
            if parameter.name.trim().is_empty()
                || parameter.name.len() > 256
                || parameter.name.chars().any(char::is_control)
                || !names.insert(&parameter.name)
            {
                return Err(
                    "metadata parameter names must be unique, nonblank and at most 256 bytes"
                        .into(),
                );
            }
            if !parameter.min_value.is_finite()
                || !parameter.max_value.is_finite()
                || parameter.min_value == parameter.max_value
                || !parameter.initial_value.is_finite()
                || !parameter.value.is_finite()
                || !(0.0..=1.0).contains(&parameter.initial_value)
                || !(0.0..=1.0).contains(&parameter.value)
            {
                return Err(
                    "metadata requires finite raw ranges and normalized initial/current values"
                        .into(),
                );
            }
            // The generic Change item is an unusual stock sentinel: its raw
            // range is 1..100, while both normalized values are 0.001.
            let last = index + 1 == self.parameters.len();
            if last != (parameter.name == "Change")
                || (last
                    && (parameter.min_value != 1.0
                        || parameter.max_value != 100.0
                        || parameter.initial_value != 0.001
                        || parameter.value != 0.001))
            {
                return Err("metadata catalog must end with the stock Change sentinel".into());
            }
        }
        if self.payload(Kind::AllParameters)?.len() > MAX_CATALOG_BYTES {
            return Err("metadata catalog exceeds the offline 256 KiB reply limit".into());
        }
        Ok(())
    }

    pub(super) fn payload(&self, kind: Kind) -> Result<Vec<u8>, String> {
        match kind {
            Kind::SplitInfo => serde_json::to_vec(&self.split_info),
            Kind::AllParameters => serde_json::to_vec(&self.parameters),
            Kind::DialogConf => return Ok(vec![self.dialog_refresh]),
        }
        .map_err(|error| error.to_string())
    }

    pub(super) fn summary(&self) -> Value {
        json!({"origin":self.origin,"split_info":self.split_info,
            "dialog_refresh":self.dialog_refresh,"parameter_count":self.parameters.len(),
            "first_dedicated_driver_index":self.driver_index(4).expect("validated fixture"),
            "last_dedicated_driver_index":self.driver_index(35).expect("validated fixture"),
            "stock_catalog_complete":self.featured_slots.is_some(),
            "featured_slots":self.featured_slots,
            "values_are_live":false,"hardware_qualified":false})
    }

    /// Stock's split calculation, with an explicit local physical-strip guard.
    pub(super) fn driver_index(&self, master: u8) -> Result<u16, String> {
        if !(4..=35).contains(&master) {
            return Err("driver index requires a dedicated master strip".into());
        }
        Ok(u16::from(master) + self.split_info.comp_point - self.split_info.afx_point)
    }
}

pub(super) fn kind(command: &wire::StockCommand) -> Option<Kind> {
    match command {
        wire::StockCommand::GetSplitInfo => Some(Kind::SplitInfo),
        wire::StockCommand::GetAllParameters => Some(Kind::AllParameters),
        wire::StockCommand::GetDialogConf => Some(Kind::DialogConf),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value() -> Value {
        json!({"origin":"synthetic_offline",
            "split_info":{"comp_size":16,"comp_point":16,"afx_size":36,"afx_point":4},
            "dialog_refresh":10,"parameters":[
                {"name":"Example#0#Gain#0","index":0,"min_value":-12.0,"max_value":12.0,"initial_value":0.5,"value":0.25},
                {"name":"Change","index":1,"min_value":1.0,"max_value":100.0,"initial_value":0.001,"value":0.001}]})
    }

    #[test]
    fn split_math_and_normalized_values_are_not_hid_parameter_ranges() {
        let fixture: Fixture = serde_json::from_value(value()).unwrap();
        fixture.validate().unwrap();
        assert_eq!(fixture.driver_index(4).unwrap(), 16);
        assert_eq!(fixture.driver_index(35).unwrap(), 47);
        assert!(fixture.driver_index(3).is_err());
        assert!(fixture.driver_index(36).is_err());
        assert_eq!(fixture.payload(Kind::DialogConf).unwrap(), [10]);
        let mut reversed = fixture.clone();
        reversed.parameters[0].min_value = 12.0;
        reversed.parameters[0].max_value = -12.0;
        reversed.validate().unwrap();
    }

    #[test]
    fn complete_stock_profiles_fit_existing_bounds_without_becoming_live_state() {
        for slots in 1..=4 {
            let fixture = Fixture::stock(slots).unwrap();
            assert_eq!(fixture.parameters.len(), 489 * usize::from(slots) + 1);
            assert_eq!(fixture.parameters[0].name, "MasterDe-esser#0#ctrl#0");
            assert_eq!(fixture.parameters.last().unwrap().name, "Change");
            assert_eq!(fixture.summary()["stock_catalog_complete"], true);
            assert_eq!(fixture.summary()["hardware_qualified"], false);
            assert_eq!(fixture.summary()["values_are_live"], false);
            assert!(fixture.payload(Kind::AllParameters).unwrap().len() <= MAX_CATALOG_BYTES);
        }
        assert!(Fixture::stock(0).is_err());
        assert!(Fixture::stock(5).is_err());
        let mut supplied = value();
        supplied["origin"] = json!("stock_static_1_9_22");
        assert!(serde_json::from_value::<Fixture>(supplied).is_err());
    }

    #[test]
    fn invalid_catalogs_and_unknown_origins_cannot_be_used_as_stock_truth() {
        for (path, bad) in [
            ("/split_info/afx_point", json!(0)),
            ("/split_info/afx_size", json!(32)),
            ("/split_info/comp_point", json!(17)),
            ("/split_info/comp_size", json!(0)),
            ("/parameters/0/index", json!(1)),
            ("/parameters/0/name", json!("Change")),
            ("/parameters/0/value", json!(2)),
            ("/parameters/0/initial_value", json!(-1)),
            ("/parameters/1/name", json!("NotChange")),
            ("/parameters/1/value", json!(0.0)),
        ] {
            let mut input = value();
            *input.pointer_mut(path).unwrap() = bad;
            assert!(
                serde_json::from_value::<Fixture>(input)
                    .unwrap()
                    .validate()
                    .is_err(),
                "{path}"
            );
        }
        let mut input = value();
        input["origin"] = json!("hardware_capture");
        assert!(serde_json::from_value::<Fixture>(input).is_err());
        let mut fixture: Fixture = serde_json::from_value(value()).unwrap();
        fixture.parameters[0].min_value = f64::INFINITY;
        assert!(fixture.validate().is_err());
    }

    #[test]
    fn catalog_count_and_encoded_size_are_bounded() {
        let mut fixture: Fixture = serde_json::from_value(value()).unwrap();
        let sentinel = fixture.parameters.pop().unwrap();
        let template = fixture.parameters[0].clone();
        fixture.parameters = (0..1000)
            .map(|index| Parameter {
                name: format!("{index:0256}"),
                index,
                ..template.clone()
            })
            .collect();
        fixture.parameters.push(Parameter {
            index: 1000,
            ..sentinel
        });
        assert!(fixture.validate().unwrap_err().contains("256 KiB"));
        fixture.parameters = vec![template; MAX_PARAMETERS + 1];
        assert!(fixture.validate().unwrap_err().contains("4096"));
    }
}
