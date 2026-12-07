use std::mem::{offset_of, size_of};

use crate::lmu::{
    LmuExtended, LmuFrame, LmuScoringInfo, LmuVehicleScoring, LmuVehicleTelemetry,
    structs::{rF2ScoringInfo, rF2VehicleScoring, rF2VehicleTelemetry, rF2Wheel},
};

use super::{
    layout::{self, Scoring, Telemetry, Vehicle},
    native::{LmuLocation, LmuNativeFrame},
};

// These ranges were compared field by field against sizeof/offsetof from the
// installed x64 SDK. The legacy wire types serve as conversion buffers for the
// public LmuFrame types. Extra native fields and the SDK pointers stay opaque.
const SCORING_VEHICLE_SIZE: usize = 584;
const SCORING_PITSTOPS: usize = 192;
const SCORING_VEHICLE_COMMON_END: usize = 536;
const WHEEL_OFFSET: usize = 848;
const WHEEL_SIZE: usize = 260;
const WHEEL_COMMON_SIZE: usize = 236;
const TELEMETRY_COMMON_SIZE: usize = 696;
const SCORING_INFO_COMMON_SIZE: usize = 340;

pub(in crate::lmu) unsafe fn fill_frame(frame: LmuNativeFrame, ptr: *const u8, out: &mut LmuFrame) {
    // The caller holds the SDK lock and the full mapping remains mapped.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, layout::MAPPING_SIZE) };
    let scoring = &bytes[layout::SCORING_OFFSET..];
    let telemetry = &bytes[layout::TELEMETRY_OFFSET..];
    let count = frame.session.map_or(0, |session| session.vehicles);
    let active = usize::from(telemetry[offset_of!(Telemetry, active)]);
    let active = if frame.telemetry_ready && active <= layout::MAX_VEHICLES {
        active
    } else {
        0
    };
    let telemetry_start = offset_of!(Telemetry, vehicles);
    let telemetry_entries = telemetry[telemetry_start..][..active * size_of::<Vehicle>()]
        .chunks_exact(size_of::<Vehicle>());
    let mut telemetry_ids = [0; layout::MAX_VEHICLES];
    for (id, entry) in telemetry_ids.iter_mut().zip(telemetry_entries.clone()) {
        *id = i32::from_le_bytes(entry[..4].try_into().unwrap());
    }

    for (idx, entry) in scoring[offset_of!(Scoring, vehicles)..]
        .chunks_exact(SCORING_VEHICLE_SIZE)
        .take(count)
        .enumerate()
    {
        let vehicle = convert_vehicle_scoring(entry);
        out.vehicles_telemetry[idx] = telemetry_ids[..active]
            .iter()
            .position(|id| *id == vehicle.id)
            .and_then(|i| telemetry_entries.clone().nth(i))
            .map_or_else(
                || LmuVehicleTelemetry {
                    id: -1,
                    ..Default::default()
                },
                convert_telemetry,
            );
        out.vehicles_scoring[idx] = vehicle;
    }
    out.num_vehicles = count;
    out.scoring_info = convert_scoring_info(scoring);
    out.extended = LmuExtended {
        session_started: u8::from(frame.session.is_some()),
        in_realtime_fc: u8::from(frame.location == LmuLocation::OnTrack),
        ..Default::default()
    };
}

fn convert_scoring_info(bytes: &[u8]) -> LmuScoringInfo {
    let mut raw = rF2ScoringInfo::default();
    let pointer = offset_of!(rF2ScoringInfo, _results_stream_ptr);
    let count = offset_of!(rF2ScoringInfo, num_vehicles);
    unsafe {
        copy_fields(&mut raw, 0, &bytes[..pointer]);
        copy_fields(&mut raw, count, &bytes[count..SCORING_INFO_COMMON_SIZE]);
    }
    raw.into()
}

fn convert_vehicle_scoring(bytes: &[u8]) -> LmuVehicleScoring {
    let mut raw = rF2VehicleScoring::default();
    unsafe {
        copy_fields(&mut raw, 0, &bytes[..SCORING_PITSTOPS]);
        copy_fields(
            &mut raw,
            offset_of!(rF2VehicleScoring, num_pitstops),
            &bytes[SCORING_PITSTOPS..SCORING_VEHICLE_COMMON_END],
        );
    }
    raw.into()
}

fn convert_telemetry(bytes: &[u8]) -> LmuVehicleTelemetry {
    let mut raw = rF2VehicleTelemetry::default();
    unsafe { copy_fields(&mut raw, 0, &bytes[..TELEMETRY_COMMON_SIZE]) };
    for (i, wheel) in bytes[WHEEL_OFFSET..].chunks_exact(WHEEL_SIZE).enumerate() {
        unsafe {
            copy_fields(
                &mut raw,
                offset_of!(rF2VehicleTelemetry, wheels) + i * size_of::<rF2Wheel>(),
                &wheel[..WHEEL_COMMON_SIZE],
            );
        }
    }
    raw.into()
}

// Callers use initialized numeric wire structs and SDK ranges with matching
// field representations. Source and destination occupy separate storage.
unsafe fn copy_fields<T>(out: &mut T, offset: usize, bytes: &[u8]) {
    assert!(offset + bytes.len() <= size_of::<T>());
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            std::ptr::from_mut(out).cast::<u8>().add(offset),
            bytes.len(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lmu::native::LmuNativeSession;

    #[test]
    fn joins_scoring_and_telemetry_by_vehicle_id_and_copies_all_wheels() {
        let mut bytes = vec![0u8; layout::MAPPING_SIZE];
        let scoring = layout::SCORING_OFFSET + offset_of!(Scoring, vehicles);
        let telemetry = layout::TELEMETRY_OFFSET + offset_of!(Telemetry, vehicles);
        bytes[layout::TELEMETRY_OFFSET] = 2;
        for (index, (id, place)) in [(42_i32, 1_u8), (17, 2), (99, 3)].into_iter().enumerate() {
            let at = scoring + index * SCORING_VEHICLE_SIZE;
            bytes[at..at + 4].copy_from_slice(&id.to_le_bytes());
            let place_at = at + offset_of!(rF2VehicleScoring, place) - 8;
            bytes[place_at] = place;
        }
        let player_at = scoring + offset_of!(rF2VehicleScoring, is_player) - 8;
        bytes[player_at] = 1;
        bytes[telemetry..telemetry + 4].copy_from_slice(&17_i32.to_le_bytes());
        let player = telemetry + size_of::<Vehicle>();
        bytes[player..player + 4].copy_from_slice(&42_i32.to_le_bytes());
        bytes[player + 356..player + 364].copy_from_slice(&5000.0_f64.to_le_bytes());
        for i in 0..4 {
            let pressure = player + WHEEL_OFFSET + i * WHEEL_SIZE + offset_of!(rF2Wheel, pressure);
            bytes[pressure..pressure + 8].copy_from_slice(&(175.0 + i as f64).to_le_bytes());
        }

        let mut frame = LmuNativeFrame {
            game_version: 14200,
            location: LmuLocation::OnTrack,
            session: Some(LmuNativeSession {
                id: 1,
                phase: 5,
                vehicles: 3,
            }),
            player: None,
            telemetry_ready: true,
        };
        let mut out = LmuFrame::new_boxed();
        unsafe { fill_frame(frame, bytes.as_ptr(), &mut out) };
        let player = out.player_telemetry().unwrap();
        assert_eq!(player.engine_rpm, 5000.0);
        assert_eq!(
            player.wheels.each_ref().map(|wheel| wheel.pressure),
            [175.0, 176.0, 177.0, 178.0]
        );
        assert_eq!(
            out.vehicles_scoring()
                .iter()
                .map(|v| (v.id, v.place))
                .collect::<Vec<_>>(),
            [(42, 1), (17, 2), (99, 3)]
        );
        assert_eq!(
            out.vehicles_telemetry()
                .iter()
                .map(|v| v.id)
                .collect::<Vec<_>>(),
            [42, 17, -1]
        );

        frame.telemetry_ready = false;
        unsafe { fill_frame(frame, bytes.as_ptr(), &mut out) };
        assert!(out.player_telemetry().is_none());
    }
}
