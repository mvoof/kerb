use std::mem::{offset_of, size_of};

use crate::SimString;

use crate::lmu::{
    LmuApplicationState, LmuExtended, LmuFrame, LmuNativeData, LmuPaths, LmuScoringInfo,
    LmuVehicleScoring, LmuVehicleTelemetry,
    structs::{rF2ScoringInfo, rF2VehicleScoring, rF2VehicleTelemetry, rF2Wheel},
};

use super::{
    layout::{self, ApplicationState, Generic, Layout, Scoring, Telemetry, Vehicle},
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

pub(super) fn fill_frame(frame: LmuNativeFrame, bytes: &[u8], out: &mut LmuFrame) {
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
    let (telemetry_entries, _) = telemetry[telemetry_start..][..active * size_of::<Vehicle>()]
        .as_chunks::<{ size_of::<Vehicle>() }>();
    let mut telemetry_ids = [0; layout::MAX_VEHICLES];
    for (id, entry) in telemetry_ids.iter_mut().zip(telemetry_entries) {
        *id = i32::from_le_bytes(entry[..4].try_into().unwrap());
    }

    let (scoring_entries, _) =
        scoring[offset_of!(Scoring, vehicles)..].as_chunks::<SCORING_VEHICLE_SIZE>();
    let mut matched = [false; layout::MAX_VEHICLES];
    for (idx, entry) in scoring_entries.iter().take(count).enumerate() {
        let vehicle = convert_vehicle_scoring(entry);
        out.vehicles_telemetry[idx] = telemetry_ids[..active]
            .iter()
            .position(|id| *id == vehicle.id)
            .map_or_else(
                || LmuVehicleTelemetry {
                    id: -1,
                    ..Default::default()
                },
                |i| {
                    matched[i] = true;
                    convert_telemetry(&telemetry_entries[i])
                },
            );
        out.vehicles_scoring[idx] = vehicle;
    }
    out.num_vehicles = count;
    out.scoring_info = if frame.session.is_some() {
        convert_scoring_info(scoring)
    } else {
        LmuScoringInfo::default()
    };
    out.extended = LmuExtended {
        session_started: u8::from(frame.session.is_some()),
        in_realtime_fc: u8::from(frame.location == LmuLocation::OnTrack),
        ..Default::default()
    };

    let native = out.native.get_or_insert_with(Default::default);
    read_native_metadata(frame, bytes, native);
    native.telemetry_vehicle_ids.clear();
    native
        .telemetry_vehicle_ids
        .extend_from_slice(&telemetry_ids[..active]);
    let player_index = telemetry[offset_of!(Telemetry, player_index)];
    native.player_vehicle_index = (telemetry[offset_of!(Telemetry, player_present)] != 0
        && usize::from(player_index) < active)
        .then_some(player_index);
    native.unscored_telemetry.clear();
    native.unscored_telemetry.extend(
        telemetry_entries
            .iter()
            .zip(matched)
            .filter(|(_, matched)| !matched)
            .map(|(bytes, _)| convert_telemetry(bytes)),
    );
}

fn read_native_metadata(frame: LmuNativeFrame, bytes: &[u8], out: &mut LmuNativeData) {
    out.events =
        std::array::from_fn(|i| u32::from_le_bytes(read_bytes(bytes, i * size_of::<u32>())));
    out.game_version = frame.game_version;
    out.ffb_torque = f32::from_le_bytes(read_bytes(bytes, offset_of!(Generic, ffb)));

    let app = &bytes[offset_of!(Generic, app)..];
    out.application = LmuApplicationState {
        window_handle: u64::from_le_bytes(read_bytes(
            app,
            offset_of!(ApplicationState, window_handle),
        )),
        width: u32::from_le_bytes(read_bytes(app, offset_of!(ApplicationState, width))),
        height: u32::from_le_bytes(read_bytes(app, offset_of!(ApplicationState, height))),
        refresh_rate: u32::from_le_bytes(read_bytes(
            app,
            offset_of!(ApplicationState, refresh_rate),
        )),
        windowed: u32::from_le_bytes(read_bytes(app, offset_of!(ApplicationState, windowed))),
        options_location: app[offset_of!(ApplicationState, location)],
        options_page: SimString::from_u8_array(read_bytes(
            app,
            offset_of!(ApplicationState, options_page),
        )),
    };
    let paths = &bytes[offset_of!(Layout, paths)..];
    out.paths = LmuPaths {
        user_data: SimString::from_u8_array(read_bytes(paths, 0)),
        custom_variables: SimString::from_u8_array(read_bytes(paths, 260)),
        steward_results: SimString::from_u8_array(read_bytes(paths, 520)),
        player_profile: SimString::from_u8_array(read_bytes(paths, 780)),
        plugins_folder: SimString::from_u8_array(read_bytes(paths, 1040)),
    };
    out.scoring_stream.clear();
    if frame.session.is_some() {
        let scoring = &bytes[layout::SCORING_OFFSET..];
        let len = u64::from_le_bytes(read_bytes(scoring, offset_of!(Scoring, stream_size)));
        let len = len.min(layout::SCORING_STREAM_CAPACITY as u64) as usize;
        let start = offset_of!(Scoring, stream);
        out.scoring_stream
            .extend_from_slice(&scoring[start..start + len]);
    }
}

fn convert_scoring_info(bytes: &[u8]) -> LmuScoringInfo {
    let mut raw = rF2ScoringInfo::default();
    let pointer = offset_of!(rF2ScoringInfo, _results_stream_ptr);
    let count = offset_of!(rF2ScoringInfo, num_vehicles);
    copy_fields(&mut raw, 0, &bytes[..pointer]);
    copy_fields(&mut raw, count, &bytes[count..SCORING_INFO_COMMON_SIZE]);
    let mut out: LmuScoringInfo = raw.into();
    out.session_time_remaining = f32::from_le_bytes(read_bytes(bytes, 340));
    out.time_of_day = f32::from_le_bytes(read_bytes(bytes, 344));
    out.is_fixed_setup = bytes[348] != 0;
    out.track_grip_level = bytes[349];
    out.cloud_coverage = bytes[350];
    out.track_limits_steps_per_penalty = bytes[351];
    out.track_limits_steps_per_point = bytes[352];

    out
}

fn convert_vehicle_scoring(bytes: &[u8]) -> LmuVehicleScoring {
    let mut raw = rF2VehicleScoring::default();
    copy_fields(&mut raw, 0, &bytes[..SCORING_PITSTOPS]);
    copy_fields(
        &mut raw,
        offset_of!(rF2VehicleScoring, num_pitstops),
        &bytes[SCORING_PITSTOPS..SCORING_VEHICLE_COMMON_END],
    );
    let mut out: LmuVehicleScoring = raw.into();
    out.steam_id = u64::from_le_bytes(read_bytes(bytes, 536));
    out.vehicle_filename = SimString::from_u8_array(read_bytes(bytes, 544));
    out.attack_mode = i16::from_le_bytes(read_bytes(bytes, 576));
    out.fuel_fraction = bytes[578];
    out.drs_state = bytes[579] != 0;

    out
}

fn convert_telemetry(bytes: &[u8]) -> LmuVehicleTelemetry {
    let mut raw = rF2VehicleTelemetry::default();
    copy_fields(&mut raw, 0, &bytes[..TELEMETRY_COMMON_SIZE]);
    let (wheels, _) = bytes[WHEEL_OFFSET..].as_chunks::<WHEEL_SIZE>();
    for (i, wheel) in wheels.iter().enumerate() {
        copy_fields(
            &mut raw,
            offset_of!(rF2VehicleTelemetry, wheels) + i * size_of::<rF2Wheel>(),
            &wheel[..WHEEL_COMMON_SIZE],
        );
    }
    let mut out: LmuVehicleTelemetry = raw.into();
    out.delta_best = f64::from_le_bytes(read_bytes(bytes, 696));
    out.battery_charge_fraction = f64::from_le_bytes(read_bytes(bytes, 704));
    out.electric_boost_motor_torque = f64::from_le_bytes(read_bytes(bytes, 712));
    out.electric_boost_motor_rpm = f64::from_le_bytes(read_bytes(bytes, 720));
    out.electric_boost_motor_temperature = f64::from_le_bytes(read_bytes(bytes, 728));
    out.electric_boost_water_temperature = f64::from_le_bytes(read_bytes(bytes, 736));
    out.electric_boost_motor_state = bytes[744];
    out.lap_invalidated = bytes[745] != 0;
    out.abs_active = bytes[746] != 0;
    out.tc_active = bytes[747] != 0;
    out.speed_limiter_active = bytes[748] != 0;
    out.wiper_state = bytes[749];
    out.tc = bytes[750];
    out.tc_max = bytes[751];
    out.tc_slip = bytes[752];
    out.tc_slip_max = bytes[753];
    out.tc_cut = bytes[754];
    out.tc_cut_max = bytes[755];
    out.abs = bytes[756];
    out.abs_max = bytes[757];
    out.motor_map = bytes[758];
    out.motor_map_max = bytes[759];
    out.migration = bytes[760];
    out.migration_max = bytes[761];
    out.front_anti_sway = bytes[762];
    out.front_anti_sway_max = bytes[763];
    out.rear_anti_sway = bytes[764];
    out.rear_anti_sway_max = bytes[765];
    out.lift_and_coast_progress = bytes[766];
    out.track_limits_steps = bytes[767];
    out.regen_kw = f32::from_le_bytes(read_bytes(bytes, 768));
    out.state_of_charge = f32::from_le_bytes(read_bytes(bytes, 772));
    out.virtual_energy = f32::from_le_bytes(read_bytes(bytes, 776));
    out.time_gap_car_ahead = f32::from_le_bytes(read_bytes(bytes, 780));
    out.time_gap_car_behind = f32::from_le_bytes(read_bytes(bytes, 784));
    out.time_gap_place_ahead = f32::from_le_bytes(read_bytes(bytes, 788));
    out.time_gap_place_behind = f32::from_le_bytes(read_bytes(bytes, 792));
    out.vehicle_model = SimString::from_u8_array(read_bytes(bytes, 796));
    out.vehicle_class = bytes[826];
    out.vehicle_championship = bytes[827];

    for (wheel, native) in out.wheels.iter_mut().zip(wheels) {
        wheel.optimal_temperature = f32::from_le_bytes(read_bytes(native, 236));
        wheel.compound_index = native[240];
        wheel.compound_type = native[241];
    }
    out
}

fn read_bytes<const N: usize>(bytes: &[u8], offset: usize) -> [u8; N] {
    bytes[offset..offset + N].try_into().unwrap()
}

/// # Safety
/// Every bit pattern must be valid for the type, and it must have no owned resources.
unsafe trait WireRecord: Copy {}

// SAFETY: These records (including the nested wheel records) contain only
// integers, floats and fixed arrays of those types. Pointer slots are byte arrays.
unsafe impl WireRecord for rF2ScoringInfo {}
unsafe impl WireRecord for rF2VehicleScoring {}
unsafe impl WireRecord for rF2VehicleTelemetry {}

fn copy_fields<T: WireRecord>(out: &mut T, offset: usize, bytes: &[u8]) {
    assert!(offset <= size_of::<T>() && bytes.len() <= size_of::<T>() - offset);
    // SAFETY: The checked range is inside out, the borrows do not overlap,
    // and WireRecord permits arbitrary byte writes.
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
        bytes[layout::TELEMETRY_OFFSET..layout::TELEMETRY_OFFSET + 3].copy_from_slice(&[3, 1, 1]);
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
        let unscored = player + size_of::<Vehicle>();
        bytes[unscored..unscored + 4].copy_from_slice(&55_i32.to_le_bytes());
        bytes[player + 356..player + 364].copy_from_slice(&5000.0_f64.to_le_bytes());
        bytes[player + 704..player + 712].copy_from_slice(&0.75_f64.to_le_bytes());
        bytes[player + 746] = 1;
        bytes[player + 768..player + 772].copy_from_slice(&12.5_f32.to_le_bytes());
        bytes[player + 796..player + 800].copy_from_slice(b"LMU\0");
        for i in 0..4 {
            let wheel = player + WHEEL_OFFSET + i * WHEEL_SIZE;
            let pressure = wheel + offset_of!(rF2Wheel, pressure);
            bytes[pressure..pressure + 8].copy_from_slice(&(175.0 + i as f64).to_le_bytes());
            bytes[wheel + 236..wheel + 240].copy_from_slice(&(350.0 + i as f32).to_le_bytes());
            bytes[wheel + 240] = i as u8;
        }
        bytes[scoring + 536..scoring + 544]
            .copy_from_slice(&0x0102_0304_0506_0708_u64.to_le_bytes());
        bytes[scoring + 578..scoring + 580].copy_from_slice(&[128, 1]);
        let info = layout::SCORING_OFFSET;
        bytes[info + 340..info + 344].copy_from_slice(&120.0_f32.to_le_bytes());
        bytes[info + 348] = 1;
        bytes[info + 552..info + 560].copy_from_slice(&5_u64.to_le_bytes());
        bytes[info + 61296..info + 61301].copy_from_slice(b"a\0b\r\n");
        bytes[68..72].copy_from_slice(&2.5_f32.to_le_bytes());
        bytes[80..84].copy_from_slice(&1920_u32.to_le_bytes());
        bytes[332..337].copy_from_slice(b"data\0");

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
        fill_frame(frame, &bytes, &mut out);
        let player = out.player_telemetry().unwrap();
        assert_eq!(player.engine_rpm, 5000.0);
        assert_eq!(player.battery_charge_fraction, 0.75);
        assert!(player.abs_active);
        assert_eq!(player.regen_kw, 12.5);
        assert_eq!(player.vehicle_model, "LMU");
        assert_eq!(player.wheels[3].optimal_temperature, 353.0);
        assert_eq!(player.wheels[3].compound_index, 3);
        let snapshot = crate::lmu::snapshot::build_snapshot(&out);
        assert_eq!(snapshot["abs_active"], crate::TelemetryValue::Bool(true));
        assert_eq!(
            snapshot["wheels[3].compound_index"],
            crate::TelemetryValue::Char(3)
        );
        let scored_player = &out.vehicles_scoring()[0];
        assert_eq!(scored_player.steam_id, 0x0102_0304_0506_0708);
        assert_eq!(scored_player.fuel_fraction, 128);
        assert!(scored_player.drs_state);
        assert_eq!(out.scoring_info.session_time_remaining, 120.0);
        assert!(out.scoring_info.is_fixed_setup);
        let native = out.native.as_deref().unwrap();
        assert_eq!(native.ffb_torque, 2.5);
        assert_eq!(native.application.width, 1920);
        assert_eq!(native.paths.user_data, "data");
        assert_eq!(native.scoring_stream, b"a\0b\r\n");
        assert_eq!(native.telemetry_vehicle_ids, [17, 42, 55]);
        assert_eq!(out.telemetry_by_id(55).unwrap().id, 55);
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
        frame.session = None;
        fill_frame(frame, &bytes, &mut out);
        assert!(out.player_telemetry().is_none());
        assert!(out.vehicles_scoring().is_empty());
        let native = out.native.as_deref().unwrap();
        assert!(native.unscored_telemetry.is_empty());
        assert!(native.scoring_stream.is_empty());
        assert_eq!(native.application.width, 1920);
    }
}
