//! Read-only inventory of the IOKit class selected by stock AFX2DAW1.2.1.
//! This neither opens a driver user client nor maps memory or starts audio.
use serde_json::{json, Value};
pub const DRIVER_CLASS: &str = "com_antelopeaudio_driver_AntelopeAudioDevice";

pub fn inventory() -> Value {
    #[cfg(target_os = "macos")]
    {
        macos::inventory()
    }
    #[cfg(not(target_os = "macos"))]
    {
        json!({"state":"unsupported_platform","driver_class":DRIVER_CLASS,"services":[],"audio_started":false,"user_client_opened":false,"selected_device_verified":false})
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::ffi::{c_char, c_void, CString};
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOServiceMatching(name: *const c_char) -> *mut c_void;
        fn IOServiceGetMatchingServices(
            port: u32,
            matching: *mut c_void,
            iterator: *mut u32,
        ) -> i32;
        fn IOIteratorNext(iterator: u32) -> u32;
        fn IOObjectRelease(object: u32) -> i32;
        fn IORegistryEntryGetRegistryEntryID(entry: u32, id: *mut u64) -> i32;
    }
    struct Object(u32);
    impl Drop for Object {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe { IOObjectRelease(self.0) };
            }
        }
    }
    pub(super) fn inventory() -> Value {
        let mut services = Vec::new();
        let mut error = None;
        unsafe {
            let name = CString::new(DRIVER_CLASS).expect("constant class");
            let dictionary = IOServiceMatching(name.as_ptr());
            if dictionary.is_null() {
                error = Some("IOKit matching dictionary unavailable".to_string());
            } else {
                let mut iterator = 0;
                let status = IOServiceGetMatchingServices(0, dictionary, &mut iterator);
                let iterator = Object(iterator);
                if status != 0 {
                    error = Some(format!("IOKit inventory failed: {status:#x}"));
                } else if iterator.0 != 0 {
                    loop {
                        let object = Object(IOIteratorNext(iterator.0));
                        if object.0 == 0 {
                            break;
                        }
                        if services.len() == 32 {
                            error = Some("IOKit inventory exceeds32 services".to_string());
                            break;
                        }
                        let mut id = 0;
                        let status = IORegistryEntryGetRegistryEntryID(object.0, &mut id);
                        if status != 0 {
                            error =
                                Some(format!("IOKit registry identity unavailable: {status:#x}"));
                            break;
                        }
                        services.push(id.to_string());
                    }
                }
            }
        }
        json!({"state":if error.is_some(){"error"} else if services.is_empty(){"absent"}else{"detected"},
            "driver_class":DRIVER_CLASS,"services":services,"error":error,"audio_started":false,
            "user_client_opened":false,"selected_device_verified":false})
    }
}
