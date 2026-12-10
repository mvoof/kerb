use kerb::{TelemetryValue, VarMeta};

#[test]
fn telemetry_value_display_float() {
    let v = TelemetryValue::Float(123.456_f32);
    assert_eq!(v.to_string(), "123.4560");
}

#[test]
fn telemetry_value_display_bitfield() {
    let v = TelemetryValue::BitField(0xDEAD);
    assert_eq!(v.to_string(), "0x0000DEAD");
}

#[test]
fn var_meta_fields() {
    let m = VarMeta {
        name: "RPM".into(),
        type_name: "f32",
        unit: "rev/min".into(),
        desc: "Engine RPM".into(),
        count: 1,
    };
    assert_eq!(m.name, "RPM");
}

#[cfg(feature = "ac-evo")]
#[test]
fn ac_snapshot_distinguishes_page_counters() {
    use kerb::ac_evo::connection::AcEvoFrame;
    use kerb::ac_evo::snapshot::build_snapshot;
    let mut frame: AcEvoFrame = unsafe { std::mem::zeroed() };
    frame.physics.packet_id = 17;
    frame.graphics.packet_id = 42;
    let snap = build_snapshot(&frame);
    let vars = kerb::ac_evo::snapshot::var_list_snapshot();
    assert!(!snap.contains_key("packet_id"));
    assert!(vars.iter().all(|var| var.name != "packet_id"));
    for (name, value, desc) in [
        ("physics_packet_id", 17, "Physics tick counter"),
        ("graphics_packet_id", 42, "Graphics tick counter"),
    ] {
        assert_eq!(snap.get(name), Some(&TelemetryValue::Int(value)));
        assert_eq!(vars.iter().find(|var| var.name == name).unwrap().desc, desc);
    }
}

#[test]
fn test_lmu_snapshot_non_empty() {
    use kerb::lmu::snapshot::build_snapshot;
    use kerb::lmu::types::LmuFrame;
    let mut frame = LmuFrame::default();
    frame.vehicles_scoring[0].is_player = 1;
    frame.num_vehicles = 1;
    let snap = build_snapshot(&frame);
    assert!(!snap.is_empty());
    assert!(snap.contains_key("id"));
}
