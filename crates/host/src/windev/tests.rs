use std::sync::Arc;

use modemist_profile::Registry;

use super::*;

fn node(id: &str, class: Option<(u8, u8, u8)>, service: &str, port: &str, label: &str) -> Node {
    let mut n = parse_instance_id(id).unwrap();
    n.class = class;
    n.service = service.into();
    n.port = port.into();
    n.label = label.into();
    n
}

fn registry() -> Arc<Registry> {
    Arc::new(modemist_cap::Profiles::builtin().registry().clone())
}

const PARENT: &str = r"USB\VID_2C7C&PID_0801\5&1A2B3C4D&0&3";

/// RM520N in its default QMI mode (2c7c:0801): DM on 0, NMEA on 1, AT on 2,
/// modem on 3, network on 4. With Quectel's driver every serial interface
/// has a COM port; without it none has a driver.
fn rm520n(driver: bool) -> Vec<Node> {
    let p = |s: &str| if driver { s.to_string() } else { String::new() };
    let ser = if driver { "qcusbser" } else { "" };
    let mut v = vec![
        node(PARENT, None, "usbccgp", "", "USB Composite Device"),
        node(r"USB\VID_2C7C&PID_0801&MI_00\6&2A9E1B&0&0000", Some((0xFF, 0xFF, 0x30)), ser, &p("COM3"), "Quectel USB DM Port (COM3)"),
        node(r"USB\VID_2C7C&PID_0801&MI_01\6&2A9E1B&0&0001", Some((0xFF, 0x00, 0x00)), ser, &p("COM4"), "Quectel USB NMEA Port (COM4)"),
        node(r"USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002", Some((0xFF, 0x00, 0x00)), ser, &p("COM5"), "Quectel USB AT Port (COM5)"),
        node(r"USB\VID_2C7C&PID_0801&MI_03\6&2A9E1B&0&0003", Some((0xFF, 0x00, 0x00)), ser, &p("COM6"), "Quectel USB Modem"),
        node(r"USB\VID_2C7C&PID_0801&MI_04\6&2A9E1B&0&0004", Some((0xFF, 0xFF, 0xFF)), "", "", "Quectel Wireless Ethernet Adapter"),
    ];
    // What CM_Get_Parent gives on Windows.
    for n in v.iter_mut().filter(|n| n.mi.is_some()) {
        n.parent = PARENT.into();
    }
    v
}

fn names(ports: &[AtPort]) -> Vec<String> {
    ports.iter().map(AtPort::name).collect()
}

#[test]
fn instance_ids() {
    let n = parse_instance_id(r"USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002").unwrap();
    assert_eq!((n.vid, n.pid, n.mi), (0x2C7C, 0x0801, Some(2)));
    assert_eq!(n.parent, r"USB\VID_2C7C&PID_0801\6&2A9E1B&0");
    assert_eq!(n.instance, r"USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002");
    let n = parse_instance_id(r"usb\vid_2c7c&pid_0801\0123456789").unwrap();
    assert_eq!((n.mi, n.parent.as_str()), (None, r"USB\VID_2C7C&PID_0801\0123456789"));
    assert!(parse_instance_id(r"USB\ROOT_HUB30\4&1B2C3D&0&0").is_none());
    assert!(parse_instance_id(r"HID\VID_046D&PID_C52B\7&1").is_none());
}

#[test]
fn classes_and_labels() {
    let ids = vec![r"USB\Class_FF&SubClass_FF&Prot_30".to_string(), r"USB\Class_FF&SubClass_FF".into(), r"USB\Class_FF".into()];
    assert_eq!(parse_class(&ids), Some((0xFF, 0xFF, 0x30)));
    assert_eq!(parse_class(&[r"USB\Class_02".to_string()]), None);
    assert_eq!(strip_port("Quectel USB AT Port (COM5)"), "Quectel USB AT Port");
    assert_eq!(strip_port("Quectel USB Modem"), "Quectel USB Modem");
}

#[test]
fn one_device_with_its_ports() {
    let ds = devices(&rm520n(true));
    assert_eq!(ds.len(), 1, "the composite parent and its interfaces are one device");
    let d = &ds[0];
    assert_eq!(d.key, "2C7C:0801/5&1A2B3C4D&0&3");
    assert_eq!(d.instance, PARENT);
    assert_eq!(d.ifaces.len(), 5, "the composite parent is not an interface");
    assert_eq!(names(&at_ports(d)), ["COM3 if0", "COM4 if1", "COM5 if2", "COM6 if3"]);
    // Documented AT interface first, DIAG and NMEA last.
    assert_eq!(names(&probe_order(&at_ports(d), Some(2))), ["COM5 if2", "COM6 if3", "COM4 if1", "COM3 if0"]);
    // Undocumented: the driver's names still lead to the AT port.
    assert_eq!(names(&probe_order(&at_ports(d), None)), ["COM5 if2", "COM6 if3", "COM4 if1", "COM3 if0"]);
}

#[test]
fn plain_names_order_by_class() {
    let p = |mi: u8, com: &str, class| AtPort { mi: Some(mi), access: Access::Com(com.into()), label: "USB Serial Device".into(), class: Some(class) };
    let ports = vec![p(0, "COM7", (0xFF, 0xFF, 0x30)), p(2, "COM8", (0x02, 0x02, 0x01)), p(4, "COM9", (0xFF, 0x00, 0x00))];
    assert_eq!(names(&probe_order(&ports, None)), ["COM8 if2", "COM9 if4", "COM7 if0"]);
}

#[test]
fn winusb_interfaces_are_at_ports_once_openable() {
    let mut nodes = rm520n(false);
    let at = nodes.iter_mut().find(|n| n.mi == Some(2)).unwrap();
    at.service = "WinUSB".into();
    // Picked by hand in Device Manager: WinUSB but no interface GUID.
    assert!(at_ports(&devices(&nodes)[0]).is_empty());
    nodes.iter_mut().find(|n| n.mi == Some(2)).unwrap().guid = true;
    assert_eq!(at_ports(&devices(&nodes)[0]), vec![AtPort { mi: Some(2), access: Access::WinUsb(2), label: "Quectel USB AT Port (COM5)".into(), class: Some((0xFF, 0, 0)) }]);
}

#[test]
fn driver_needs_for_the_at_port() {
    let vendor = modemist_profile::Driver { url: "https://example.com/driver".into(), source: "microsoft".into(), note: "n".into() };
    let d = &devices(&rm520n(true))[0];
    assert!(driver_needs(d, Some(2), true, Some(&vendor)).is_empty(), "vendor driver: COM ports, nothing missing");

    let d = &devices(&rm520n(false))[0];
    let n = driver_needs(d, Some(2), false, Some(&vendor));
    assert_eq!(n.len(), 1);
    assert_eq!((n[0].part.as_str(), n[0].state.as_str(), n[0].interface), ("at", "no_driver", Some(2)));
    assert_eq!(n[0].fixes, ["winusb", "download", "update"]);
    assert_eq!(n[0].instance, r"USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002");
    assert_eq!(n[0].guid(), AT_GUID);

    // Undocumented AT interface: never WinUSB on a guess.
    let n = driver_needs(d, None, false, None);
    assert_eq!((n[0].interface, n[0].fixes.len()), (None, 0));

    // WinUSB picked by hand: only the GUID is missing.
    let mut nodes = rm520n(false);
    nodes.iter_mut().find(|n| n.mi == Some(2)).unwrap().service = "WinUSB".into();
    let n = driver_needs(&devices(&nodes)[0], Some(2), false, None);
    assert_eq!((n[0].state.as_str(), n[0].fixes.clone()), ("no_guid", vec!["winusb".to_string()]));

    // Some other driver without a COM port.
    let mut nodes = rm520n(false);
    nodes.iter_mut().find(|n| n.mi == Some(2)).unwrap().service = "libusbK".into();
    let n = driver_needs(&devices(&nodes)[0], Some(2), false, Some(&vendor));
    assert_eq!((n[0].state.as_str(), n[0].fixes.clone()), ("other_driver", vec!["download".to_string(), "update".into(), "devmgmt".into()]));
}

#[test]
fn driver_needs_for_adb() {
    let mut nodes = rm520n(true);
    let mut adb = node(r"USB\VID_2C7C&PID_0801&MI_05\6&2A9E1B&0&0005", Some((0xFF, 0x42, 0x01)), "", "", "ADB Interface");
    adb.parent = PARENT.into();
    nodes.push(adb);
    let d = &devices(&nodes)[0];
    assert!(driver_needs(d, Some(2), false, None).is_empty(), "ADB only matters where Modemist can be installed");
    let n = driver_needs(d, Some(2), true, None);
    assert_eq!(n.len(), 1);
    assert_eq!((n[0].part.as_str(), n[0].state.as_str(), n[0].interface), ("adb", "no_driver", Some(5)));
    assert_eq!(n[0].guid(), ADB_GUID);
    assert!(!at_ports(d).iter().any(|p| p.mi == Some(5)), "ADB is never an AT port");

    let last = nodes.last_mut().unwrap();
    last.service = "WinUSB".into();
    last.guid = true;
    assert!(driver_needs(&devices(&nodes)[0], Some(2), true, None).is_empty());
}

#[test]
fn candidates_with_and_without_driver() {
    let s = WinScanner::new(registry());
    let c = s.candidates(&rm520n(true));
    assert_eq!(c.len(), 1);
    assert!(!c[0].no_at, "{c:?}");
    assert!(c[0].drivers.is_empty());
    assert_eq!((c[0].vid, c[0].pid), (0x2C7C, 0x0801));
    assert_eq!(c[0].instance, PARENT);
    assert!(!c[0].key.contains('.'));

    let c = s.candidates(&rm520n(false));
    assert_eq!(c.len(), 1);
    assert!(c[0].no_at);
    assert!(c[0].reason.contains("no driver"), "{}", c[0].reason);
    assert!(c[0].reason.contains("quectel.com"), "the profile's driver link: {}", c[0].reason);
    assert_eq!(c[0].drivers[0].fixes, ["winusb", "download"]);
    let json = serde_json::to_value(&c[0]).unwrap();
    assert_eq!(json["drivers"][0]["part"], "at");
    assert!(json["drivers"][0].get("instance").is_none(), "instance IDs stay inside");
}

#[test]
fn other_vendors_are_left_alone() {
    let s = WinScanner::new(registry());
    let nodes = vec![node(r"USB\VID_1A86&PID_7523\5&2&0&1", Some((0xFF, 0x01, 0x02)), "CH341SER_A64", "COM10", "USB-SERIAL CH340 (COM10)")];
    assert!(s.candidates(&nodes).is_empty(), "no AT to an Arduino");
    let mut s = WinScanner::new(registry());
    s.only = Some("COM10".into());
    assert_eq!(s.candidates(&nodes).len(), 1, "unless picked by hand");
    s.only = Some("1a86:7523".into());
    assert_eq!(s.candidates(&nodes).len(), 1);
}

#[test]
fn helper_arguments() {
    assert!(helper_args_ok(r"USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002", AT_GUID));
    assert!(helper_args_ok(r"USB\VID_2C7C&PID_0801&MI_05\6&2A9E1B&0&0005", ADB_GUID));
    assert!(!helper_args_ok(PARENT, AT_GUID), "an interface, not the whole device");
    assert!(!helper_args_ok(r"USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002 /x", AT_GUID));
    assert!(!helper_args_ok(r"PCI\VEN_8086&DEV_1234&MI_02\3", AT_GUID));
    assert!(!helper_args_ok(r"USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002", "{E1DB5DD7-E7DE-4536-9FD4-27275CAFE32}"));
    assert!(!helper_args_ok(r"USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002", "E1DB5DD7-E7DE-4536-9FD4-27275CAFE320"));
}

#[test]
fn only_known_targets_open() {
    assert!(open_target("http://example.com").is_err());
    assert!(open_target("file:///etc/passwd").is_err());
    assert!(open_target("calc.exe").is_err());
}
