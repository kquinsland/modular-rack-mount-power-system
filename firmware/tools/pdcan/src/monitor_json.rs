//! Versioned, passive `SocketCAN` JSON Lines export.
use crate::{CliError, CliResult};
use pdcan_protocol::diag::{FAN_POLICY, FAN_RELEASE, SETTINGS, USB_C_IGNORE_NO_LOAD, USB_C_PATH};
use pdcan_protocol::diag_bus as bus;
use pdcan_protocol::{
    self as protocol,
    diag::{
        BACKPLANE_REQUEST_ID, BACKPLANE_RESPONSE_ID, CC_UNDRIVE, FAN_DUTY, FAN_TACH_SAMPLE,
        FIVE_VOLTS, FIXED_5V, IDENTITY, INA_SAMPLE, MODULE_SAMPLE, MODULE_STATUS, OFF, ON,
        PDO_100W, PDO_100W_UNMARKED, PDO_SETTINGS, PORT_CONTROLS, PORT_RESTORE, REQUEST_ID,
        RESPONSE_ID, RESTORE, STATUS, TYPEC_1500, TYPEC_3000, TYPEC_LIMIT, TYPEC_ONLY, VERSION,
    },
};
use serde_json::{Value, json};
use socketcan::{CanAnyFrame, CanFdSocket, EmbeddedFrame as _, Frame as _, Socket, SocketOptions};
use std::{
    fmt::Write as _,
    io::{self, Write},
    time::SystemTime,
};

pub(crate) const DIAG_OPS: &[(&str, u8)] = &[
    ("status", STATUS),
    ("carrier-settings", SETTINGS),
    ("backplane-settings", SETTINGS),
    ("on", ON),
    ("off", OFF),
    ("identity", IDENTITY),
    ("module-status", MODULE_STATUS),
    ("module-sample", MODULE_SAMPLE),
    ("pdo-settings", PDO_SETTINGS),
    ("pdo-100w", PDO_100W),
    ("pdo-100w-unmarked", PDO_100W_UNMARKED),
    ("five-volts", FIVE_VOLTS),
    ("restore", RESTORE),
    ("port-controls", PORT_CONTROLS),
    ("cc-undrive", CC_UNDRIVE),
    ("fixed-5v", FIXED_5V),
    ("typec-only", TYPEC_ONLY),
    ("port-restore", PORT_RESTORE),
    ("usb-c-path", USB_C_PATH),
    ("usb-c-ignore-no-load", USB_C_IGNORE_NO_LOAD),
    ("typec-limit", TYPEC_LIMIT),
    ("typec-1500", TYPEC_1500),
    ("typec-3000", TYPEC_3000),
    ("ina-sample", INA_SAMPLE),
    ("backplane-ina-sample", INA_SAMPLE),
    ("fan-duty", FAN_DUTY),
    ("fan-release", FAN_RELEASE),
    ("backplane-fan-tach", FAN_TACH_SAMPLE),
];

pub(crate) fn short_response(name: &str, op: u8, bytes: &[u8; 16]) -> Value {
    let mut result = json!({"operation":name,"pd_enable":bytes[11]!=0});
    if matches!(op, FAN_DUTY | FAN_RELEASE) {
        return json!({"operation":name,"fan1_percent":bytes[12],"fan2_percent":bytes[13],
            "j9_percent":bytes[12],"j11_percent":bytes[13]});
    }
    match op {
        IDENTITY => {
            result["chip_version"] = bytes[12].into();
            result["system_max_power_W"] = bytes[13].into();
        }
        MODULE_STATUS => {
            result["protocol"] = bytes[12].into();
            result["pd_revision_code"] = bytes[13].into();
            result["port_1_online"] = (bytes[14] != 0).into();
            result["buck_enabled"] = (bytes[15] != 0).into();
        }
        PDO_SETTINGS | PDO_100W | PDO_100W_UNMARKED => {
            result["registers_122_125_12a_12b"] = serde_json::json!(&bytes[12..16]);
            result["emarker_policy"] = (bytes[12] & 2 != 0).into();
            result["automatic_fixed_current"] = (bytes[13] & 128 != 0).into();
            result["manual_20v_mA"] =
                (((u32::from(bytes[14]) << 2) | u32::from(bytes[15] >> 6)) * 10).into();
        }
        USB_C_PATH | USB_C_IGNORE_NO_LOAD => {
            result["mode"] = (bytes[12] >> 5).into();
            result["path_status"] = bytes[13].into();
            result["c_no_load_enabled"] = (bytes[14] & 32 != 0).into();
        }
        TYPEC_LIMIT | TYPEC_1500 | TYPEC_3000 => {
            result["reg_115"] = bytes[12].into();
            result["reg_07"] = bytes[13].into();
            result["advertised_mA"] = (if bytes[12] & 8 == 0 { 1500 } else { 3000 }).into();
            result["limit_mA"] =
                ((1000 + 50 * u32::from(bytes[13] & 127)) >> (bytes[13] >> 7)).into();
        }
        PORT_CONTROLS | CC_UNDRIVE | FIXED_5V | TYPEC_ONLY | PORT_RESTORE => {
            result["cc_undriven"] = (bytes[12] != 0).into();
            result["dpdm_enabled"] = (bytes[13] != 0).into();
            result["pd_enabled"] = (bytes[14] != 0).into();
            result["voltage_options"] = bytes[15].into();
        }
        FIVE_VOLTS | RESTORE => result["voltage_options"] = bytes[12].into(),
        _ => {}
    }
    result
}

pub(crate) fn settings_fields(data: &[u8], backplane: bool) -> Value {
    let word = |i: usize| u32::from_le_bytes(data[i..i + 4].try_into().unwrap());
    let mut fields = json!({"generation":word(12),"emergency_latched":data[11]!=0});
    if backplane {
        fields["fan1_percent"] = data[17].into();
        fields["fan2_percent"] = data[18].into();
    } else {
        fields["enabled"] = (data[17] != 0).into();
        fields["max_voltage_mv"] = word(18).into();
        fields["max_current_ma"] = word(22).into();
        fields["max_power_mw"] = word(26).into();
    }
    fields
}

pub(crate) fn tach_fields(bytes: &[u8]) -> Value {
    let word = |i| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
    let window = word(16);
    let hz = |edges| (window != 0).then(|| f64::from(edges) * 1e6 / f64::from(window));
    json!({"sequence":word(12), "window_us":window, "j9_edges":word(20), "j11_edges":word(24),
           "fan1_edges":word(20), "fan2_edges":word(24), "fan1_Hz":hz(word(20)), "fan2_Hz":hz(word(24)),
           "max_gap_us":word(28), "j9_Hz":hz(word(20)), "j11_Hz":hz(word(24))})
}

fn bus_fields(op: u8, data: &[u8], reply: bool) -> Value {
    let name = match op {
        bus::PROBE => "probe",
        bus::TRANSFER => "transfer",
        bus::READ => "read",
        bus::WRITE => "write",
        _ => "update",
    };
    let mut value = json!({"operation":name,"bus":"i2c","direction":if reply {"reply"} else {"request"},
        "node":data[10],"address":data[12],"requester":data[11]});
    if reply {
        value["result_code"] = data[18].into();
    } else {
        value["cached_only"] = (data[18] == 1).into();
    }
    value
}

fn policy_fields(data: &[u8], reply: bool) -> Value {
    let mut decoded = json!({"operation":"fan-policy","node":2,"fan_id":data[11], "direction":if reply { "reply" } else { "request" }});
    if reply {
        decoded["result_code"] = data[10].into();
        if let Ok(fields) = crate::fan_policy::response(data) {
            decoded["fields"] = fields;
        }
    } else {
        decoded["action"] = match data[10] {
            0 => "show",
            1 => "set",
            2 => "clear",
            _ => "unknown",
        }
        .into();
    }
    decoded
}

fn diagnostic(id: u32, data: &[u8], fd: bool) -> Option<Value> {
    let (backplane, reply) = match u16::try_from(id).ok()? {
        REQUEST_ID => (false, false),
        RESPONSE_ID => (false, true),
        BACKPLANE_REQUEST_ID => (true, false),
        BACKPLANE_RESPONSE_ID => (true, true),
        _ => return None,
    };
    if data.first() != Some(&VERSION) {
        return None;
    }
    let op = *data.get(1)?;
    if fd && data.len() == 64 && (bus::PROBE..=bus::UPDATE).contains(&op) {
        return Some(bus_fields(op, data, reply));
    }
    if fd && backplane && op == FAN_POLICY && data.len() == 24 {
        return Some(policy_fields(data, reply));
    }
    let telemetry = matches!(op, INA_SAMPLE | MODULE_SAMPLE | FAN_TACH_SAMPLE | SETTINGS);
    let expected_len = if fd && reply && telemetry {
        48
    } else if fd {
        16
    } else {
        8
    };
    if data.len() != expected_len
        || (!fd && telemetry)
        || (backplane
            && !matches!(
                op,
                INA_SAMPLE | FAN_TACH_SAMPLE | FAN_DUTY | FAN_RELEASE | SETTINGS
            ))
        || (!backplane && matches!(op, FAN_TACH_SAMPLE | FAN_DUTY | FAN_RELEASE))
        || (!fd && matches!(op, FAN_DUTY | FAN_RELEASE))
    {
        return None;
    }
    let name = if backplane && op == SETTINGS {
        "backplane-settings"
    } else if backplane && op == INA_SAMPLE {
        "backplane-ina-sample"
    } else {
        DIAG_OPS.iter().find(|(_, code)| *code == op)?.0
    };
    let mut decoded = json!({"operation":name,"direction":if reply {"reply"} else {"request"},
        "node":if backplane {2} else {1}});
    if !reply {
        if op == FAN_DUTY {
            decoded["fan1_percent"] = data[10].into();
            decoded["fan2_percent"] = data[11].into();
            decoded["j9_percent"] = data[10].into();
            decoded["j11_percent"] = data[11].into();
        }
        return Some(decoded);
    }
    let code = if fd { data[10] } else { data[3] & 127 };
    decoded["result_code"] = code.into();
    if code != 0 {
        return Some(decoded);
    }
    if fd && data.len() == 48 {
        let field = |i: usize| f64::from(i32::from_le_bytes(data[i..i + 4].try_into().unwrap()));
        match op {
            SETTINGS => decoded["fields"] = settings_fields(data, backplane),
            FAN_TACH_SAMPLE => decoded["fields"] = tach_fields(data),
            INA_SAMPLE => {
                decoded["source"] = if backplane {
                    "Backplane INA237"
                } else {
                    "Carrier INA237"
                }
                .into();
                decoded["measurements"] = json!({"voltage_V":field(12)/1000., "current_A":field(20)/1000.,
                    "power_W":field(24)/1000., "temperature_C":field(28)/100.});
            }
            MODULE_SAMPLE if !backplane => {
                let volts = field(16) / 1e6;
                let amps = field(20) / 1e6;
                decoded["source"] = "MOD1 output".into();
                decoded["measurements"] =
                    json!({"voltage_V":volts,"current_A":amps,"power_W":volts*amps});
                decoded["input_voltage_V"] = (field(12) / 1e6).into();
                decoded["port2_current_A"] = (field(24) / 1e6).into();
            }
            _ => {}
        }
    } else {
        let mut bytes = [0; 16];
        if fd {
            bytes.copy_from_slice(data);
        } else {
            bytes[11] = data[3] >> 7;
            bytes[12..].copy_from_slice(&data[4..]);
        }
        decoded["fields"] = short_response(name, op, &bytes);
    }
    Some(decoded)
}

fn extended(raw: u32, data: &[u8]) -> Option<Value> {
    let id = protocol::ExtendedId::new(raw).ok()?;
    let mut d = match protocol::decode_header(id).ok()? {
        protocol::DecodedHeader::Operational(h) => {
            json!({"class":format!("{:?}",h.class),"node":h.node,
            "target":h.target,"opcode":h.opcode,"priority":h.priority,"requester":h.requester.get()})
        }
        protocol::DecodedHeader::Commissioning(h) => {
            json!({"class":"Commissioning","priority":h.priority,"opcode":h.opcode,"token":h.token,"requester":h.requester.get()})
        }
    };
    if let Ok(header) = protocol::Header::decode(id)
        && let Ok(node) = pdcan_types::NodeId::new(header.node)
        && header.requester != pdcan_types::RequesterId::PROTOCOL
        && header.opcode <= 1
        && id == protocol::diag::addressed_id(node, header.requester, header.opcode == 1)
    {
        let legacy = match (
            pdcan_types::allocation::Pool::Backplane.contains(node),
            header.opcode == 1,
        ) {
            (true, true) => BACKPLANE_RESPONSE_ID,
            (true, false) => BACKPLANE_REQUEST_ID,
            (false, true) => RESPONSE_ID,
            (false, false) => REQUEST_ID,
        };
        if let Some(mut fields) = diagnostic(u32::from(legacy), data, true) {
            fields["node"] = header.node.into();
            fields["requester"] = header.requester.get().into();
            fields["class"] = "Debug".into();
            return Some(fields);
        }
    }
    if let Ok((_, report)) = protocol::allocation::decode_fault(id, data) {
        d["event"] = "allocation_fault".into();
        d["uid"] = crate::format_uid(report.uid).into();
        d["disputed_node_id"] = report.node_id.get().into();
        d["reason"] = format!("{:?}", report.reason).into();
        return Some(d);
    }
    if let Some(message) = protocol::slots::SlotMessage::decode(id, data) {
        d["message"] = format!("{message:?}").into();
        return Some(d);
    }
    if let Ok((node, uid)) = protocol::decode_button_press(id, data) {
        d["event"] = "button_press".into();
        d["uid"] = crate::format_uid(uid).into();
        d["node"] = node.into();
    } else if let Ok(t) = protocol::decode_temperature(id, data) {
        let r = t.reading;
        d["source"] = format!(
            "node {} {:?} {:016x}",
            t.node, r.sensor.source, r.sensor.identifier
        )
        .into();
        if r.sensor.source == pdcan_types::TemperatureSource::OneWire {
            d["rom"] = format!("{:016x}", r.sensor.identifier.swap_bytes()).into();
        }
        d["sequence"] = r.sequence.into();
        d["status"] = format!("{:?}", r.status).into();
        d["measurements"] =
            json!({"temperature_C":r.temperature_centi_c.map(|n|f64::from(n)/100.)});
    } else if let Ok(p) = protocol::decode_power(id, data) {
        let r = p.reading;
        d["source"] = format!("node {} {:?}", p.node, r.source).into();
        d["sequence"] = r.sequence.into();
        d["measurements"] = json!({"voltage_V":f64::from(r.voltage_mv)/1000.,
            "current_A":f64::from(r.current_ma)/1000., "power_W":f64::from(r.power_mw)/1000.});
    } else {
        macro_rules! detail {
            ($($decoder:ident),+) => {$(
                if let Ok(message)=protocol::$decoder(id,data) {
                    d["message"]=format!("{message:?}").into();return Some(d);
                }
            )+};
        }
        detail!(
            decode_control_request,
            decode_command_response,
            decode_node_state,
            decode_node_info,
            decode_fan_state,
            decode_heartbeat,
            decode_binding,
            decode_commissioning,
            decode_firmware_status,
            decode_firmware_ack,
            decode_firmware_request
        );
    }
    Some(d)
}

fn record(interface: &str, f: &CanAnyFrame) -> Value {
    let fd = matches!(f, CanAnyFrame::Fd(_));
    let remote = matches!(f, CanAnyFrame::Remote(_));
    let error = matches!(f, CanAnyFrame::Error(_));
    let id = match f {
        CanAnyFrame::Error(e) => e.error_bits(),
        _ => f.raw_id(),
    };
    let data = if remote { &[][..] } else { f.data() };
    let decoded = if error || remote {
        None
    } else if f.is_extended() {
        if fd { extended(id, data) } else { None }
    } else {
        diagnostic(id, data, fd)
    };
    let mut hex = String::with_capacity(data.len() * 2);
    for byte in data {
        write!(hex, "{byte:02x}").unwrap();
    }
    json!({"v":1,"interface":interface,"timestamp_s":SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs_f64(),
        "id":id,"extended":f.is_extended(),"fd":fd,"brs":matches!(f,CanAnyFrame::Fd(v) if v.is_brs()),
        "esi":matches!(f,CanAnyFrame::Fd(v) if v.is_esi()),"remote":remote,"error":error,"dlc":f.dlc(),
        "length":data.len(),"data":hex,"decoded":decoded})
}

pub(crate) fn matches_probe(rom: u64, id: protocol::ExtendedId, data: &[u8]) -> bool {
    protocol::decode_temperature(id, data).is_ok_and(|t| {
        t.reading.sensor.source == pdcan_types::TemperatureSource::OneWire
            && t.reading.sensor.identifier == rom
    })
}

pub(crate) fn stream(
    socket: &CanFdSocket,
    interface: &str,
    count: Option<usize>,
    sensor: Option<u64>,
) -> CliResult<()> {
    socket
        .set_error_filter_accept_all()
        .map_err(|e| CliError::Transport(e.to_string()))?;
    let mut stdout = io::stdout().lock();
    let mut displayed = 0;
    while count.is_none_or(|n| displayed < n) {
        let frame = socket
            .read_frame()
            .map_err(|e| CliError::Transport(format!("read from {interface}: {e}")))?;
        if let Some(rom) = sensor
            && !matches!(&frame, CanAnyFrame::Fd(f)
            if f.is_extended() && protocol::ExtendedId::new(f.raw_id()).is_ok_and(|id| matches_probe(rom, id, f.data())))
        {
            continue;
        }
        displayed += 1;
        if let Err(e) = writeln!(stdout, "{}", record(interface, &frame)) {
            if e.kind() == io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(CliError::Transport(e.to_string()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use socketcan::{CanDataFrame, CanRemoteFrame, StandardId};

    #[test]
    fn unknown_classic_and_remote_records_retain_wire_fields() {
        let id = StandardId::new(0x111).unwrap();
        let raw = record("vcan0", &CanDataFrame::new(id, &[0, 255]).unwrap().into());
        assert_eq!(raw["data"], "00ff");
        assert_eq!(raw["length"], 2);
        assert!(raw["decoded"].is_null());
        let remote = record("vcan0", &CanRemoteFrame::new_remote(id, 8).unwrap().into());
        assert_eq!(remote["remote"], true);
        assert_eq!(remote["data"], "");
        assert_eq!(remote["dlc"], 8);
    }

    #[test]
    fn backplane_fan_diagnostics_preserve_header_order_and_frame_type() {
        let mut cmd = [0; 16];
        cmd[..2].copy_from_slice(&[VERSION, FAN_DUTY]);
        cmd[10..12].copy_from_slice(&[85, 10]);
        let request = diagnostic(u32::from(BACKPLANE_REQUEST_ID), &cmd, true).unwrap();
        assert_eq!(request["fan1_percent"], request["j9_percent"]);
        assert_eq!(request["fan2_percent"], request["j11_percent"]);
        assert_eq!(request["j9_percent"], 85);
        assert_eq!(request["j11_percent"], 10);
        assert!(diagnostic(u32::from(REQUEST_ID), &cmd, true).is_none());

        let mut reply = [0; 48];
        reply[..2].copy_from_slice(&[VERSION, FAN_TACH_SAMPLE]);
        reply[16..20].copy_from_slice(&1_000_000u32.to_le_bytes());
        reply[20..24].copy_from_slice(&55u32.to_le_bytes());
        reply[24..28].copy_from_slice(&57u32.to_le_bytes());
        let value = diagnostic(u32::from(BACKPLANE_RESPONSE_ID), &reply, true).unwrap();
        assert_eq!(value["fields"]["fan1_Hz"], 55.0);
        assert_eq!(value["fields"]["fan2_Hz"], 57.0);
        assert_eq!(value["fields"]["j9_Hz"], 55.0);
        assert_eq!(value["fields"]["j11_Hz"], 57.0);
        assert!(diagnostic(u32::from(BACKPLANE_RESPONSE_ID), &reply, false).is_none());
    }

    #[test]
    fn standard_fd_diagnostic_readings_have_signed_current_and_si_units() {
        let mut bytes = [0; 48];
        bytes[..2].copy_from_slice(&[VERSION, INA_SAMPLE]);
        bytes[12..16].copy_from_slice(&24005_i32.to_le_bytes());
        bytes[20..24].copy_from_slice(&(-125_i32).to_le_bytes());
        let id = u32::from(BACKPLANE_RESPONSE_ID);
        let value = diagnostic(id, &bytes, true).unwrap();
        assert_eq!(value["source"], "Backplane INA237");
        assert_eq!(value["measurements"]["voltage_V"], 24.005);
        assert_eq!(value["measurements"]["current_A"], -0.125);
        bytes[10] = 2;
        assert!(diagnostic(id, &bytes, true).unwrap()["measurements"].is_null());
    }
}
