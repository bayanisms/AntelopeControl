//! Stock AFX configuration reads. Explicit names and page addresses, no device
//! opening, write authority, feature/license inference or automatic scheduling.
use ac_proto::Protocol;
use ac_schema::Value;
use std::collections::BTreeMap;

pub mod amp_bank;
pub mod cabinet;
pub mod cabinet_data;
mod cabinet_fft;
pub mod cabinet_native;
pub mod firmware_banks;
pub mod indexed;

#[path = "afx_config_catalog.rs"]
mod catalog;
pub use catalog::AFX_CONFIG_CATALOG;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigMode {
    Bulk,
    EqualizerPages,
    IndexedExcluded,
    OversizedExcluded,
}

#[derive(Debug)]
pub struct AfxConfigSpec {
    pub type_id: u8,
    pub name: &'static str,
    pub request: &'static str,
    pub mode: ConfigMode,
    pub records: u8,
    pub parts: u8,
    pub max_instances: u8,
    pub record_bytes: u16,
}

#[derive(Debug, Clone, Copy)]
pub struct ConfigPage {
    spec: &'static AfxConfigSpec,
    part: u8,
    first_instance: u8,
    ext3: u8,
}

impl ConfigPage {
    pub fn spec(&self) -> &'static AfxConfigSpec {
        self.spec
    }
    pub fn part(&self) -> u8 {
        self.part
    }
    pub fn ext3(&self) -> u8 {
        self.ext3
    }

    pub fn for_part(type_id: u8, part: u8) -> Result<Self, String> {
        let spec = AFX_CONFIG_CATALOG
            .iter()
            .find(|spec| spec.type_id == type_id)
            .ok_or_else(|| format!("unknown/unmapped AFX type {type_id}"))?;
        match spec.mode {
            ConfigMode::IndexedExcluded => {
                return Err(format!("{}: indexed GET requires an instance body and separate stock flag/call qualification", spec.request));
            }
            ConfigMode::OversizedExcluded => {
                return Err(format!("{}: declared response exceeds one 304-byte HID payload; multipart handling unverified", spec.request));
            }
            ConfigMode::Bulk | ConfigMode::EqualizerPages => {}
        }
        if part >= spec.parts {
            return Err(format!(
                "{}: part {part} outside 0..{}",
                spec.request, spec.parts
            ));
        }
        Ok(Self {
            spec,
            part,
            first_instance: part * spec.records,
            ext3: if spec.mode == ConfigMode::EqualizerPages {
                part
            } else {
                type_id
            },
        })
    }

    pub fn for_instance(type_id: u8, instance: u8) -> Result<Self, String> {
        let first = Self::for_part(type_id, 0)?;
        if instance >= first.spec.max_instances {
            return Err(format!(
                "{}: instance {instance} outside 0..{}",
                first.spec.request, first.spec.max_instances
            ));
        }
        Self::for_part(type_id, instance / first.spec.records)
    }

    pub fn contains(&self, instance: u8) -> bool {
        instance >= self.first_instance && instance < self.first_instance + self.spec.records
    }

    pub fn validate_schema(&self, protocol: &Protocol) -> Result<(), String> {
        let spec = protocol
            .request_spec(self.spec.request)
            .map_err(|e| e.to_string())?;
        let returns = spec.returns.as_ref().ok_or("AFX GET lacks returns")?;
        let bits = returns
            .fields
            .iter()
            .map(|field| {
                field
                    .as_simple()
                    .map(|field| field.ty.bit_width())
                    .ok_or("unsupported AFX field shape")
            })
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .sum::<u32>();
        if spec.header.report_id.as_deref() != Some("0x74")
            || spec.header.ext2 != 7
            || spec.header.ext3 != self.spec.type_id
            || spec
                .params
                .as_ref()
                .is_some_and(|params| !params.fields.is_empty())
            || returns.count != Some(u32::from(self.spec.records))
            || bits != u32::from(self.spec.record_bytes) * 8
        {
            return Err(format!(
                "{}: schema differs from the stock AFX read layout",
                self.spec.request
            ));
        }
        Ok(())
    }

    pub fn encode_get(&self, protocol: &mut Protocol) -> Result<Vec<u8>, String> {
        self.validate_schema(protocol)?;
        protocol
            .encode_get_named(self.spec.request, Some(self.ext3))
            .map_err(|e| e.to_string())
    }

    /// Select by the logical instance, rather than the page's local array index.
    /// Only selected/loaded records are semantic state; unused hardware records
    /// can be uninitialized and are not granted authority.
    pub fn record<'a>(
        &self,
        records: &'a [Value],
        instance: u8,
    ) -> Result<&'a BTreeMap<String, Value>, String> {
        if records.len() != usize::from(self.spec.records) || !self.contains(instance) {
            return Err("AFX record count or logical instance does not match its page".into());
        }
        let Value::Object(fields) = &records[usize::from(instance - self.first_instance)] else {
            return Err("AFX configuration is not an object".into());
        };
        if fields
            .get("enabled")
            .and_then(Value::as_u64)
            .is_none_or(|value| value > u64::from(u8::MAX))
        {
            return Err("selected AFX configuration lacks a raw enabled byte".into());
        }
        Ok(fields)
    }

    pub fn decode(
        &self,
        protocol: &Protocol,
        frame: &[u8],
        instance: u8,
    ) -> Result<BTreeMap<String, Value>, String> {
        self.validate_schema(protocol)?;
        if frame.len() > 320 {
            return Err("AFX response exceeds the supported single HID frame".into());
        }
        let Value::Array(records) = protocol
            .decode_get_response_at(self.spec.request, Some(self.ext3), frame)
            .map_err(|e| e.to_string())?
        else {
            return Err("AFX response must be a counted array".into());
        };
        self.record(&records, instance).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn protocol() -> Protocol {
        Protocol::load(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../devices/discrete4/report_format.json"),
        )
        .unwrap()
    }

    #[test]
    fn explicit_names_and_eq_pages_cover_the_supported_stock_layouts() {
        assert_eq!(AFX_CONFIG_CATALOG.len(), 51);
        assert_eq!(ConfigPage::for_instance(1, 0).unwrap().ext3, 0);
        assert_eq!(ConfigPage::for_instance(1, 7).unwrap().first_instance, 0);
        assert_eq!(ConfigPage::for_instance(1, 8).unwrap().ext3, 1);
        assert_eq!(ConfigPage::for_instance(1, 15).unwrap().first_instance, 8);
        assert_eq!(
            ConfigPage::for_instance(2, 15).unwrap().spec.request,
            "get_compressor_configs"
        );
        assert_eq!(
            ConfigPage::for_instance(21, 0).unwrap().spec.request,
            "get_VEQ-STU 089_conf"
        );
        assert_eq!(
            ConfigPage::for_instance(29, 0).unwrap().spec.request,
            "get_X903_conf"
        );
        let mut supported = 0;
        for spec in AFX_CONFIG_CATALOG {
            if let Ok(query) = ConfigPage::for_instance(spec.type_id, 15) {
                query.validate_schema(&protocol()).unwrap();
                assert_eq!(query.encode_get(&mut protocol()).unwrap()[0], 0x74);
                supported += 1;
            }
        }
        assert_eq!(supported, 46);
        for id in [3, 4, 63, 64, 77, 0, 255] {
            assert!(ConfigPage::for_instance(id, 0).is_err());
        }
        assert!(ConfigPage::for_instance(1, 16).is_err());
        assert!(ConfigPage::for_part(1, 2).is_err());
        assert!(ConfigPage::for_part(2, 1).is_err());
    }

    #[test]
    fn independently_packed_vectors_decode_all_pages_signed_values_and_boundary_instances() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/afx_config_reads_1.9.22.json"
        ))
        .unwrap();
        let mut pages = 0;
        for example in fixture["synthetic_examples"].as_array().unwrap() {
            let tid = example["type_id"].as_u64().unwrap() as u8;
            let part = example["part"].as_u64().unwrap() as u8;
            let page = ConfigPage::for_part(tid, part).unwrap();
            let raw = hex::decode(example["response_hex"].as_str().unwrap()).unwrap();
            for instance in example["loaded_instances"].as_array().unwrap() {
                let instance = instance.as_u64().unwrap() as u8;
                let fields = page.decode(&protocol(), &raw, instance).unwrap();
                assert_eq!(fields["enabled"].as_u64(), Some(1));
                if tid == 1 {
                    let Value::Array(bands) = &fields["biquads"] else {
                        panic!()
                    };
                    let Value::Object(band) = &bands[0] else {
                        panic!()
                    };
                    assert_eq!(band["gain"].as_i64(), Some(-i64::from(instance) - 1));
                }
            }
            pages += 1;
        }
        assert_eq!(pages, 47);
    }

    #[test]
    fn wrong_page_truncation_and_rejection_fail_while_unknown_enabled_bytes_stay_raw() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../devices/discrete4/fixtures/afx_config_reads_1.9.22.json"
        ))
        .unwrap();
        let page = ConfigPage::for_instance(1, 15).unwrap();
        let sample = &fixture["synthetic_examples"][1];
        let raw = hex::decode(sample["response_hex"].as_str().unwrap()).unwrap();
        assert!(page.decode(&protocol(), &raw, 15).is_ok());
        assert!(page.decode(&protocol(), &raw, 7).is_err());
        assert!(page.decode(&protocol(), &raw[..raw.len() - 1], 15).is_err());
        let mut wrong = raw.clone();
        wrong[12] = 0;
        assert!(page.decode(&protocol(), &wrong, 15).is_err());
        let mut rejected = raw.clone();
        rejected[3] = 0x80;
        assert!(page.decode(&protocol(), &rejected, 15).is_err());
        let mut invalid = raw.clone();
        *invalid.last_mut().unwrap() = 50;
        assert_eq!(
            page.decode(&protocol(), &invalid, 15).unwrap()["enabled"].as_u64(),
            Some(50)
        );
        let mut protocol = protocol();
        protocol
            .format
            .requests
            .get_mut(page.spec.request)
            .unwrap()
            .returns
            .as_mut()
            .unwrap()
            .count = Some(16);
        assert!(page.encode_get(&mut protocol).is_err());
    }
}
