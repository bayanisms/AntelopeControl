use crate::model::ReportFormat;
use std::fs;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SchemaError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

pub fn load_report_format(path: impl AsRef<Path>) -> Result<ReportFormat, SchemaError> {
    let data = fs::read_to_string(path)?;
    let fmt: ReportFormat = serde_json::from_str(&data)?;
    Ok(fmt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn repo_report_format() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../devices/discrete4/report_format.json")
    }

    #[test]
    fn loads_discrete4_schema() {
        let path = repo_report_format();
        assert!(path.exists(), "missing {}", path.display());
        let fmt = load_report_format(&path).expect("load");
        assert!(fmt.requests.contains_key("set_pre_gain"));
        assert!(fmt.requests.contains_key("set_routing"));
        assert!(fmt.requests.contains_key("set_mixer"));
        assert!(fmt.requests.contains_key("set_afx_order"));
        assert!(
            fmt.cyclic_reports.contains_key("0x73")
                || fmt
                    .cyclic_reports
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("0x73"))
        );
        let pre = fmt.request("set_pre_gain").unwrap();
        assert_eq!(pre.params.as_ref().unwrap().payload_id, Some(16));
    }

    #[test]
    fn cyclic_0x73_width() {
        let fmt = load_report_format(repo_report_format()).unwrap();
        let fields = fmt.cyclic_fields(0x73).expect("0x73");
        let bits: u32 = fields
            .iter()
            .filter_map(|f| f.as_simple())
            .map(|s| s.ty.bit_width())
            .sum();
        // Expected ~228 bytes from earlier analysis
        assert_eq!(bits % 8, 0, "not byte aligned: {bits} bits");
        assert_eq!(bits / 8, 228);
    }
}
