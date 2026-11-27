//! HID transport + Discrete4 session.
//!
//! SET-capable HID I/O is disabled by default. Automatic GETs have a separate,
//! pinned identity and request allowlist with no write-enable API.
//! Unvalidated write framing has already caused a critical device fault in the field.

pub mod afx2daw;
pub mod afx2daw_driver;
#[cfg(unix)]
pub mod afx2daw_image;
#[cfg(unix)]
pub mod afx2daw_resource_client;
#[cfg(unix)]
pub mod afx2daw_resource_owner;
#[cfg(unix)]
pub mod afx2daw_transport;
pub mod afx_config;
pub mod afx_meters;
pub mod feature_mask;
mod hid;
mod observer;
mod qualification;
mod query;
mod session;

pub use hid::{
    enumerate_discrete4, live_hid_allowed, live_token_valid, open_discrete4, open_discrete4_exact,
    open_discrete4_get_only, open_discrete4_observer, select_control_interface,
    detect_control_serial, validate_hydration_get_report, validate_hydration_identity, DeviceInfo, GetOnlyHidTransport,
    HidError, HidTransport, LiveGuard, ReadOnlyHidTransport, DISCRETE4_INTERFACE, LIVE_HID_ENV,
    LIVE_HID_TOKEN,
};
pub use observer::{
    decode_cyclic_event, validate_cyclic_report, AfxMetersEvent, CyclicEvent, CyclicReportKind,
    DiscreteObserver, MainStatusEvent, ObserverError, AFX_METERS_BODY_LEN, AFX_METERS_REPORT_LEN,
    MAIN_STATUS_BODY_LEN, MAIN_STATUS_REPORT_LEN,
};
pub use qualification::{
    lookup_plan, run_generic_cycle, run_generic_qualification, run_qualification,
    run_read_only_get, run_read_only_get_on_device, run_read_only_query_on_device, CapabilityKind,
    GenericCycleError, GenericCyclePlan, GenericCycleResult, GovernedPlan, PlanFieldType,
    QualificationConfig, QualificationError, QualificationIo, QualificationResult,
    QualifiedWriteCapability, SurveyError, GOVERNED_PLANS, QUALIFICATION_TOKEN,
    WRITE_QUALIFIED_CAPABILITIES,
};
pub use query::{run_read_only_query, GetDiagnostics, GetError, GetReply};
pub use session::{default_report_format_path, DiscreteSession, SessionError};
