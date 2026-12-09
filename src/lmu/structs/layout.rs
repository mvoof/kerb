use std::mem::{offset_of, size_of};

// LMU 1.4.2.0, Steam build 25661166, MSVC x64. Unused fields are opaque,
// including the in-process pointers in ScoringInfoV01.
pub(in crate::lmu) const MAX_VEHICLES: usize = 104;
pub(in crate::lmu) const UPDATE_TELEMETRY: u32 = 11;
pub(in crate::lmu) const UPDATE_SCORING: u32 = 10;
pub(in crate::lmu) const END_SESSION: u32 = 7;
pub(in crate::lmu) const START_SESSION: u32 = 6;
pub(in crate::lmu) const UNLOAD: u32 = 5;
pub(in crate::lmu) const LOAD: u32 = 4;
pub(in crate::lmu) const EXIT: u32 = 1;

#[repr(C, packed(4))]
pub(in crate::lmu) struct ApplicationState {
    pub window_handle: u64,
    pub width: u32,
    pub height: u32,
    pub refresh_rate: u32,
    pub windowed: u32,
    pub location: u8,
    pub options_page: [u8; 31],
    unused: [u8; 204],
}

#[repr(C, packed(4))]
pub(in crate::lmu) struct Generic {
    pub events: [u32; 16],
    pub game_version: i32,
    pub ffb: f32,
    pub app: ApplicationState,
}

#[repr(C, packed(4))]
pub(in crate::lmu) struct ScoringInfo {
    track: [u8; 64],
    pub session: i32,
    unused: [u8; 36],
    pub vehicles: i32,
    pub phase: u8,
    unused_flags: [u8; 6],
    pub in_realtime: u8,
    suffix: [u8; 432],
}

#[repr(C, align(8))]
pub(in crate::lmu) struct Scoring {
    pub info: ScoringInfo,
    alignment: [u8; 4],
    pub stream_size: [u8; 8],
    pub vehicles: [[u8; 584]; MAX_VEHICLES],
    pub stream: [u8; SCORING_STREAM_CAPACITY],
}

pub(in crate::lmu) const SCORING_STREAM_CAPACITY: usize = 65536;

#[repr(C, packed(4))]
pub(in crate::lmu) struct Vehicle {
    pub id: i32,
    delta_time: f64,
    pub elapsed: f64,
    unused: [u8; 336],
    pub rpm: f64,
    other_rpm_and_temperatures: [u8; 24],
    pub throttle: f64,
    suffix: [u8; 1492],
}

#[repr(C)]
pub(in crate::lmu) struct Telemetry {
    pub active: u8,
    pub player_index: u8,
    pub player_present: u8,
    pub vehicles: [Vehicle; MAX_VEHICLES],
}

#[repr(C)]
pub(in crate::lmu) struct Layout {
    pub generic: Generic,
    pub paths: [[u8; 260]; 5],
    pub scoring: Scoring,
    pub telemetry: Telemetry,
}

pub(in crate::lmu) const MAPPING_SIZE: usize = size_of::<Layout>();
pub(in crate::lmu) const SCORING_OFFSET: usize = offset_of!(Layout, scoring);
pub(in crate::lmu) const TELEMETRY_OFFSET: usize = offset_of!(Layout, telemetry);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_sdk_x64_layout() {
        // sizeof/offsetof measured with MSVC on the installed SDK headers.
        assert_eq!(MAPPING_SIZE, 324824);
        assert_eq!(size_of::<Generic>(), 332);
        assert_eq!(offset_of!(Generic, game_version), 64);
        assert_eq!(offset_of!(Generic, app), 72);
        assert_eq!(offset_of!(Generic, ffb), 68);
        assert_eq!(size_of::<ApplicationState>(), 260);
        assert_eq!(offset_of!(ApplicationState, location), 24);
        assert_eq!(offset_of!(ApplicationState, options_page), 25);
        assert_eq!(offset_of!(Layout, paths), 332);
        assert_eq!(SCORING_OFFSET, 1632);
        assert_eq!(size_of::<Scoring>(), 126832);
        assert_eq!(offset_of!(Scoring, vehicles), 560);
        assert_eq!(offset_of!(Scoring, stream_size), 552);
        assert_eq!(offset_of!(Scoring, stream), 61296);
        assert_eq!(size_of::<ScoringInfo>(), 548);
        assert_eq!(offset_of!(ScoringInfo, session), 64);
        assert_eq!(offset_of!(ScoringInfo, vehicles), 104);
        assert_eq!(offset_of!(ScoringInfo, phase), 108);
        assert_eq!(offset_of!(ScoringInfo, in_realtime), 115);
        assert_eq!(TELEMETRY_OFFSET, 128464);
        assert_eq!(size_of::<Telemetry>(), 196356);
        assert_eq!(offset_of!(Telemetry, active), 0);
        assert_eq!(offset_of!(Telemetry, player_index), 1);
        assert_eq!(offset_of!(Telemetry, player_present), 2);
        assert_eq!(offset_of!(Telemetry, vehicles), 4);
        assert_eq!(size_of::<Vehicle>(), 1888);
        assert_eq!(offset_of!(Vehicle, id), 0);
        assert_eq!(offset_of!(Vehicle, elapsed), 12);
        assert_eq!(offset_of!(Vehicle, rpm), 356);
        assert_eq!(offset_of!(Vehicle, throttle), 388);
    }
}
