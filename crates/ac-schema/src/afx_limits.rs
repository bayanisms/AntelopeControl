//! Discrete4 processing scope, independent of each effect's instance pool.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AfxLimits {
    pub input_channels: u8,
    pub slots_per_strip: u8,
    pub daw_channels: u8,
}

impl AfxLimits {
    pub fn allows_strip(self, strip: u8) -> bool {
        self.input_channels <= 4
            && self.slots_per_strip <= 4
            && self.daw_channels <= 32
            && if strip < 4 {
                strip < self.input_channels
            } else {
                strip < 36 && strip - 4 < self.daw_channels
            }
    }

    pub fn allows_chain(self, strip: u8, count: usize) -> bool {
        self.allows_strip(strip) && count <= usize::from(self.slots_per_strip)
    }
}
