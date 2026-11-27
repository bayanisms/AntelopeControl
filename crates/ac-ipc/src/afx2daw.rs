//! Explicit channel-owner RPCs. These keys are local RPC context, not fields in
//! the native stock FIFO protocol and not process authentication.
use crate::{ControlIntent, ControlReceipt};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelKey {
    #[serde(with = "crate::epoch")]
    pub device_epoch: u64,
    #[serde(with = "crate::epoch")]
    pub lease_id: u64,
    pub master: u8,
    pub width: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelPhase {
    Active,
    Restoring,
    Releasing,
    Faulted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelLease {
    pub key: ChannelKey,
    pub phase: ChannelPhase,
    pub error: Option<String>,
    pub bindings: Vec<ChannelBinding>,
    #[serde(with = "crate::epoch")]
    pub binding_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelBinding {
    pub type_id: u8,
    pub instance: u8,
    pub physical_slot: u8,
    pub automation_slot: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeParameterEdit {
    CompressorTaw { value: u16 },
    AmpModel { model: u8 },
    EqFilter { band: u8, filter: u8 },
    CabinetPosition { coordinate: String, value: f64 },
    CabinetChoice { field: String, value: u8 },
}

/// Exact last confirmed scope retained by one logical native client. Reclaim
/// validates observations and renews a lease; it never changes hardware.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryClaim {
    pub origin: ChannelKey,
    pub release_requested: bool,
    pub orders: Vec<Vec<crate::AfxSlotIdentity>>,
    pub bindings: Vec<ChannelBinding>,
    pub document: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryResult {
    pub origin: ChannelKey,
    /// None means a previously confirmed release was independently observed.
    pub lease: Option<ChannelLease>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelStatus {
    #[serde(with = "crate::epoch")]
    pub device_epoch: u64,
    pub prepared: bool,
    pub reserved_strips: Vec<u8>,
    pub excluded_strips: Vec<u8>,
    pub leases: Vec<ChannelLease>,
    pub orphaned_leases: Vec<ChannelLease>,
    pub error: Option<String>,
    /// This channel backend alone does not publish the native stock endpoint.
    pub plugin_listener_active: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChannelOperation {
    Prepare,
    ReclaimAll {
        claims: Vec<RecoveryClaim>,
        #[serde(default)]
        retired: Vec<ChannelKey>,
    },
    /// Explicit saved-journal adoption. Reads and verifies complete scopes;
    /// a fresh daemon may reconstruct ownership only after every scope matches.
    AdoptSaved {
        claims: Vec<RecoveryClaim>,
        #[serde(default)]
        retired: Vec<ChannelKey>,
    },
    Allocate {
        width: u8,
    },
    Release {
        key: ChannelKey,
    },
    /// Release and exclude these addresses until a new pool preparation. Native
    /// wire messages carry no lease ID; late messages must not reach a new user.
    ReleaseRetired {
        key: ChannelKey,
    },
    /// Explicit recovery: exclude this scope without clearing hardware. Old
    /// clients lose write authority and the strip is not returned to the pool.
    Abandon {
        key: ChannelKey,
    },
    Control {
        key: ChannelKey,
        intent: ControlIntent,
        #[serde(default)]
        binding_revision: Option<String>,
    },
    /// Native event-32 frame, resolved against the exact confirmed assignment.
    Automate {
        key: ChannelKey,
        binding_revision: String,
        frame_hex: String,
    },
    EditNativeParameter {
        key: ChannelKey,
        binding_revision: String,
        slot: u8,
        type_id: u8,
        edit: NativeParameterEdit,
    },
    ReadSettings {
        key: ChannelKey,
    },
    ReadNativeSettings {
        key: ChannelKey,
    },
    RestoreSettings {
        key: ChannelKey,
        memento: serde_json::Value,
    },
    /// Lossless app/editor state. Stock file imports keep their widget codec.
    RestoreNativeSettings {
        key: ChannelKey,
        document: serde_json::Value,
        #[serde(default)]
        binding_revision: Option<String>,
    },
    /// Matches stock's close query: outstanding leases prevent stopping.
    Stop,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", content = "value", rename_all = "snake_case")]
pub enum ChannelReply {
    Recovered(Vec<RecoveryResult>),
    Status(ChannelStatus),
    Lease(ChannelLease),
    Control(ControlReceipt),
    Settings(serde_json::Value),
    Automation(AutomationReceipt),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AutomationReceipt {
    pub disposition: AutomationDisposition,
    pub control: Option<ControlReceipt>,
    /// Stock suppresses feedback for incoming DAW changes, including no-ops.
    pub suppress_immediate_feedback: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationDisposition {
    Applied,
    Unchanged,
    Ignored,
}

/// Native-host supervision is explicit; stock publication selects the fixed
/// plugin endpoints, while private sessions use isolated transport names.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostOperation {
    Status,
    InspectRecovery {
        directory: std::path::PathBuf,
    },
    ResumePrivate {
        #[serde(with = "crate::epoch")]
        device_epoch: u64,
        directory: std::path::PathBuf,
        recovery_directory: std::path::PathBuf,
        expected_source_sha256: String,
        #[serde(default = "host_auto_recover")]
        auto_recover: bool,
    },
    StartPrivate {
        #[serde(with = "crate::epoch")]
        device_epoch: u64,
        directory: std::path::PathBuf,
        #[serde(default = "host_auto_recover")]
        auto_recover: bool,
    },
    StartStock {
        #[serde(with = "crate::epoch")]
        device_epoch: u64,
        directory: std::path::PathBuf,
        #[serde(default = "host_auto_recover")]
        auto_recover: bool,
    },
    ResumeStock {
        #[serde(with = "crate::epoch")]
        device_epoch: u64,
        directory: std::path::PathBuf,
        recovery_directory: std::path::PathBuf,
        expected_source_sha256: String,
        #[serde(default = "host_auto_recover")]
        auto_recover: bool,
    },
    Recover {
        #[serde(with = "crate::epoch")]
        device_epoch: u64,
    },
    Stop {
        #[serde(default)]
        preserve: bool,
    },
}
fn host_auto_recover() -> bool {
    true
}

#[cfg(test)]
mod host_tests {
    use super::*;
    #[test]
    fn host_operations_keep_full_epochs_and_refuse_unknown_capabilities() {
        let op = HostOperation::StartPrivate {
            device_epoch: u64::MAX,
            directory: "/private/session".into(),
            auto_recover: true,
        };
        let value = serde_json::to_value(&op).unwrap();
        assert_eq!(value["device_epoch"], u64::MAX.to_string());
        assert_eq!(
            serde_json::from_value::<HostOperation>(value.clone()).unwrap(),
            op
        );
        for bad in [
            serde_json::json!({"operation":"start_unknown","device_epoch":"1"}),
            {
                let mut v = value.clone();
                v["renderer"] = "/arbitrary/program".into();
                v
            },
        ] {
            assert!(serde_json::from_value::<HostOperation>(bad).is_err());
        }
        let stock = serde_json::json!({"operation":"start_stock","device_epoch":u64::MAX.to_string(),"directory":"/private/session"});
        assert_eq!(
            serde_json::from_value::<HostOperation>(stock).unwrap(),
            HostOperation::StartStock {
                device_epoch: u64::MAX,
                directory: "/private/session".into(),
                auto_recover: true
            }
        );
    }
}
