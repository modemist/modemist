use crate::*;

#[test]
fn csq() {
    let c = parse_csq(&["+CSQ: 24,99"]).unwrap();
    assert_eq!(
        c,
        Csq {
            rssi_dbm: Some(-65),
            ber: None
        }
    );
    let c = parse_csq(&["+CSQ: 99,99"]).unwrap();
    assert_eq!(c.rssi_dbm, None, "unknown rssi should be None");
    assert_eq!(parse_csq(&["garbage"]), Err(Error::NoAnswer));
}

#[test]
fn cesq() {
    let c = parse_cesq(&["+CESQ: 99,99,255,255,20,56,62,72,75"]).unwrap();
    assert_eq!(
        c,
        Cesq {
            rsrq_db: Some(-10.0),
            rsrp_dbm: Some(-85.0),
            ss_rsrq_db: Some(-12.0),
            ss_rsrp_dbm: Some(-85.0),
            ss_sinr_db: Some(14.5),
        }
    );
    // LTE only, old format without NR fields, NR unknown.
    let c = parse_cesq(&["+CESQ: 99,99,255,255,255,255"]).unwrap();
    assert!(c.rsrp_dbm.is_none() && c.ss_rsrp_dbm.is_none(), "{c:?}");
}

#[test]
fn cops() {
    let o = parse_cops(&[r#"+COPS: 0,0,"CHINA MOBILE",12"#]).unwrap();
    assert!(
        o.name == "CHINA MOBILE" && o.act == Some(12) && o.act_name == "5G SA",
        "{o:?}"
    );
    let o = parse_cops(&["+COPS: 0"]).unwrap(); // not registered
    assert!(o.name.is_empty() && o.act.is_none(), "{o:?}");
    let o = parse_cops(&[r#"+COPS: 0,2,"46001",7"#]).unwrap();
    assert!(
        o.name == "46001" && o.format == 2 && o.act_name == "LTE",
        "{o:?}"
    );
}

#[test]
fn reg() {
    let r = parse_reg(&[r#"+CEREG: 2,1,"6A0B","2A1B3C4",7"#], "+CEREG:").unwrap();
    assert!(r.stat == 1 && r.is_registered(), "{r:?}");
    let r = parse_reg(&["+C5GREG: 0,2"], "+C5GREG:").unwrap();
    assert!(
        r.stat == 2 && !r.is_registered() && r.name == "searching",
        "{r:?}"
    );
    assert!(
        parse_reg(&["+CEREG: 0,1"], "+C5GREG:").is_err(),
        "wrong prefix should fail"
    );
}

#[test]
fn sim() {
    assert_eq!(sim_state(&["+CPIN: READY"], "OK"), "READY");
    let none: [&str; 0] = [];
    assert_eq!(sim_state(&none, "+CME ERROR: 10"), "NOT INSERTED");
    assert_eq!(
        sim_state(&none, "+CME ERROR: SIM not inserted"),
        "NOT INSERTED"
    );
}

#[test]
fn identity() {
    assert_eq!(parse_imei(&["860000000000001"]), "860000000000001");
    assert_eq!(
        parse_imei(&[r#"+CGSN: "860000000000001""#]),
        "860000000000001"
    );
    assert_eq!(
        text(&["+CGMR: RM520NGLAAR01A08M4G"], "+CGMR:"),
        "RM520NGLAAR01A08M4G"
    );
    assert_eq!(text(&["Quectel"], "+CGMI:"), "Quectel");
    assert_eq!(parse_cfun(&["+CFUN: 1,0"]), Ok(1));
}

#[test]
fn iccid() {
    // ICCID 89860012345678901234 is stored nibble-swapped.
    assert_eq!(
        parse_iccid(&[r#"+CRSM: 144,0,"98680021436587092143""#]),
        "89860012345678901234"
    );
    // 19-digit ICCID padded with F.
    assert_eq!(
        parse_iccid(&[r#"+CRSM: 144,0,"986800214365870921F3""#]),
        "8986001234567890123"
    );
    assert_eq!(parse_iccid(&[r#"+CRSM: 106,130,"""#]), "");
}

#[test]
fn sms_lines() {
    let st = parse_cpms(&[r#"+CPMS: "ME",3,180,"ME",3,180,"ME",3,180"#]).unwrap();
    assert_eq!(
        st,
        Storage {
            name: "ME".into(),
            used: 3,
            total: 180
        }
    );
    assert_eq!(parse_cnmi(&["+CNMI: 2,1,0,0,0"]), Ok((2, 1)));
    assert_eq!(
        parse_cmti(r#"+CMTI: "SM",12"#),
        Some(("SM".to_string(), 12))
    );
    let got = parse_cmgl(&[
        "+CMGL: 0,1,,24",
        "0891683108200005F0040D91688118325476F80000622021",
        "+CMGL: 3,0,,30",
        "not hex",
        "+CMGL: 4,3,\"x\",20",
        "00",
    ]);
    assert!(
        got.len() == 2
            && got[0].index == 0
            && got[0].stat == 1
            && got[1].index == 4
            && got[1].stat == 3,
        "{got:?}"
    );
}

#[test]
fn cmgr() {
    assert_eq!(
        parse_cmgr(&["+CMGR: 0,,24", "0891683108200005F0"]),
        Some((0, "0891683108200005F0".to_string()))
    );
    assert_eq!(parse_cmgr(&["+CMGR: 0,,24"]), None, "no PDU line");
}

#[test]
fn cireg() {
    struct Case {
        lines: &'static [&'static str],
        reg: bool,
        voice: bool,
        sms: bool,
        err: bool,
    }
    let case = |lines, reg, voice, sms, err| Case {
        lines,
        reg,
        voice,
        sms,
        err,
    };
    for c in [
        case(&["+CIREG: 0,1"], true, false, false, false),
        case(&["+CIREG: 0,0"], false, false, false, false),
        case(&["+ CIREG: 0,1,5"], true, true, true, false), // FM650 manual
        case(&["+CIREG: 2,1,4"], true, false, true, false),
        case(&["OK"], false, false, false, true),
    ] {
        let got = parse_cireg(c.lines);
        let ims = got.clone().unwrap_or_default();
        assert!(
            got.is_err() == c.err
                && ims.registered == c.reg
                && ims.voice == c.voice
                && ims.sms == c.sms,
            "{:?}: got {got:?}",
            c.lines
        );
    }
}

#[test]
fn pdp_contexts() {
    let ctx = parse_cgdcont(&[
        r#"+CGDCONT: 1,"IPV4V6","cmnet","0.0.0.0,0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0",0,0,0,0"#,
        r#"+CGDCONT: 2,"IPV4V6","ims","0.0.0.0",0,0"#,
        r#"+CGDCONT: 3,"IPV4V6","SOS","0.0.0.0",0,0,0,0,1"#,
    ]);
    assert!(
        ctx.len() == 3
            && ctx[0].apn == "cmnet"
            && !ctx[0].ims
            && ctx[1].ims
            && ctx[2].ims
            && ctx[0].pdp_type == "IPV4V6",
        "{ctx:?}"
    );
    let act = parse_cgact(&["+CGACT: 1,1", "+CGACT: 2,1", "+CGACT: 3,0"]);
    assert!(act[&1] && act[&2] && !act[&3], "{act:?}");
    let rdp = parse_cgcontrdp(&[
        r#"+CGCONTRDP: 1,5,"cmnet","10.12.34.56.255.255.255.0","10.12.34.1","211.136.17.107","211.136.20.203""#,
        r#"+CGCONTRDP: 1,5,"cmnet","36.4.1.2.0.0.0.0.0.0.0.0.0.0.0.1.255.255.255.255.255.255.255.255.0.0.0.0.0.0.0.0","","36.9.0.0.0.0.0.0.0.0.0.0.0.0.0.1","""#,
        r#"+CGCONTRDP: 2,6,"ims","2409:8000::1 ffff::","","","""#,
    ]);
    let c1 = &rdp[&1];
    assert!(
        c1.apn == "cmnet"
            && c1.addrs == ["10.12.34.56", "2404:102::1"]
            && c1.dns.len() == 3
            && c1.dns[0] == "211.136.17.107",
        "{c1:?}"
    );
    assert_eq!(rdp[&2].addrs[0], "2409:8000::1");
}

#[test]
fn cgauth() {
    let got = parse_cgauth(&[
        r#"+CGAUTH: 1,1,"user","pw""#,
        r#"+CGAUTH: 3,0,"""#,
        "+CGAUTH: x,1",
        "OK",
    ]);
    assert!(
        got.len() == 2
            && got[&1].protocol == 1
            && got[&1].username == "user"
            && got[&1].password == "pw"
            && got[&3].protocol == 0,
        "{got:?}"
    );
    assert_eq!(auth_number("pap_chap"), Some(3));
    assert_eq!(AUTH_NAMES[2], "chap");
    assert_eq!(auth_name(2), Some("chap"));
    assert_eq!(auth_name(7), None);
}

#[test]
fn clcc() {
    let calls = parse_clcc(&[
        r#"+CLCC: 1,1,4,0,0,"13800000000",129"#,
        "+CLCC: 2,0,0,1,0",
        "OK",
    ])
    .unwrap();
    assert!(
        calls.len() == 2
            && calls[0].incoming
            && calls[0].state == 4
            && calls[0].number == "13800000000"
            && calls[0].voice()
            && !calls[1].voice(),
        "{calls:?}"
    );
    let bad: [&[&str]; 4] = [
        &["+CLCC: 1,1"],
        &["+CLCC: 1,1,9,0,0"],
        &["+CLCC: 1,0,0,0,0", "+CLCC: 1,0,2,0,0"],
        &["+CLCC: x,0,0,0,0"],
    ];
    for lines in bad {
        assert!(parse_clcc(lines).is_err(), "accepted {lines:?}");
    }
    assert_eq!(
        parse_clip(r#"+CLIP: "+8613800000000",145,"",0,"",0"#),
        Some("+8613800000000".into())
    );
    assert_eq!(
        parse_clip(r#"+CLIP: "evil;AT",129"#),
        Some(String::new()),
        "unsafe number kept"
    );
}

// ------------------------------------------------------------------ beyond the Go tests

#[test]
fn clcc_error_texts() {
    let err = |l: &str| parse_clcc(&[l]).unwrap_err().to_string();
    assert_eq!(err("+CLCC: 1,1"), r#"+CLCC: 2 fields in "+CLCC: 1,1""#);
    assert_eq!(
        err("+CLCC: 1,x,0,0,0"),
        r#"+CLCC: field 2 of "+CLCC: 1,x,0,0,0" is not a number"#
    );
    assert_eq!(
        err("+CLCC: 1,1,9,0,0"),
        r#"+CLCC: out of range in "+CLCC: 1,1,9,0,0""#
    );
    assert_eq!(
        parse_clcc(&["+CLCC: 1,0,0,0,0", "+CLCC: 1,0,2,0,0"])
            .unwrap_err()
            .to_string(),
        "+CLCC: index 1 twice"
    );
    assert_eq!(
        Error::NoAnswer.to_string(),
        "baseline: expected line not found"
    );
}

#[test]
fn numbers_as_go_64_bit() {
    // Go's int is 64 bits on the reference build; COPS keeps the clamped
    // value strconv.Atoi returns with its range error.
    assert_eq!(parse_cfun(&["+CFUN: 2147483648"]), Ok(2147483648));
    assert_eq!(
        parse_cops(&[r#"+COPS: 0,99999999999999999999,"x""#])
            .unwrap()
            .format,
        i64::MAX
    );
    assert_eq!(parse_cops(&[r#"+COPS: 0,x,"x""#]).unwrap().format, 0);
    assert_eq!(reg_name(99), "stat 99");
}

#[test]
fn data_context_choice() {
    let ctx = |cid, active, ims| PdpContext {
        cid,
        active,
        ims,
        ..PdpContext::default()
    };
    assert_eq!(
        data_context(&[
            ctx(1, false, true),
            ctx(2, false, false),
            ctx(3, true, false)
        ])
        .unwrap()
        .cid,
        3
    );
    assert_eq!(
        data_context(&[
            ctx(1, true, true),
            ctx(2, false, false),
            ctx(3, false, false)
        ])
        .unwrap()
        .cid,
        2
    );
    assert!(data_context(&[ctx(1, true, true)]).is_none());
    assert!(data_context(&[]).is_none());
}

#[test]
fn addresses() {
    let rdp = parse_cgcontrdp(&[
        r#"+CGCONTRDP: 1,5,"a","fe80::1%wwan0","","0.0.0.0","::""#,
        r#"+CGCONTRDP: 2,5,"b","0.0.0.0.0.0.0.0.0.0.255.255.1.2.3.4","","1.2.3","1.2.3.256.0.0.0.0""#,
        r#"+CGCONTRDP: 3,5,"c","1.02.3.4","","","""#,
    ]);
    assert_eq!(rdp[&1].addrs, ["fe80::1%wwan0"]);
    assert!(rdp[&1].dns.is_empty());
    assert_eq!(rdp[&2].addrs, ["::ffff:1.2.3.4"]);
    assert!(rdp[&2].dns.is_empty());
    assert!(rdp[&3].addrs.is_empty(), "netip refuses leading zeros");
}

#[test]
fn json_matches_go() {
    assert_eq!(
        j(&parse_csq(&["+CSQ: 24,99"]).unwrap()),
        r#"{"rssi_dbm":-65}"#
    );
    assert_eq!(
        j(&parse_cesq(&["+CESQ: 99,99,255,255,20,56,62,72,75"]).unwrap()),
        r#"{"rsrp_dbm":-85,"rsrq_db":-10,"ss_rsrp_dbm":-85,"ss_rsrq_db":-12,"ss_sinr_db":14.5}"#
    );
    assert_eq!(j(&Cesq::default()), "{}");
    assert_eq!(
        j(&parse_cops(&[r#"+COPS: 0,0,"CHINA MOBILE",12"#]).unwrap()),
        r#"{"name":"CHINA MOBILE","act":12,"act_name":"5G SA"}"#
    );
    assert_eq!(j(&Operator::default()), "{}");
    assert_eq!(
        j(&parse_reg(&["+CEREG: 0,0"], "+CEREG:").unwrap()),
        r#"{"stat":0,"name":"not registered"}"#
    );
    assert_eq!(
        j(&parse_cireg(&["+CIREG: 0,0"]).unwrap()),
        r#"{"registered":false}"#
    );
    assert_eq!(
        j(&parse_cireg(&["+CIREG: 2,1,5"]).unwrap()),
        r#"{"registered":true,"voice":true,"sms":true,"ext":5}"#
    );
    assert_eq!(
        j(&parse_cgdcont(&[r#"+CGDCONT: 1,"ip","cmnet""#])[0]),
        r#"{"cid":1,"type":"IP","apn":"cmnet","active":false}"#
    );
    let full = PdpContext {
        cid: 2,
        pdp_type: String::new(),
        apn: "ims".into(),
        active: true,
        addrs: vec!["10.0.0.1".into()],
        dns: vec!["10.0.0.2".into()],
        ims: true,
    };
    assert_eq!(
        j(&full),
        r#"{"cid":2,"apn":"ims","active":true,"addrs":["10.0.0.1"],"dns":["10.0.0.2"],"ims":true}"#
    );
    assert_eq!(j(&Storage::default()), r#"{"name":"","used":0,"total":0}"#);
    assert_eq!(
        j(&parse_clcc(&[r#"+CLCC: 1,1,4,0,1,"10086",129"#]).unwrap()[0]),
        r#"{"index":1,"incoming":true,"state":4,"mode":0,"multiparty":true,"number":"10086"}"#
    );
    assert_eq!(
        j(&ClccCall::default()),
        r#"{"index":0,"incoming":false,"state":0,"mode":0}"#
    );

    // And back.
    let c: Cesq = serde_json::from_str(r#"{"rsrp_dbm":-85,"ss_sinr_db":14.5}"#).unwrap();
    assert_eq!(
        c,
        Cesq {
            rsrp_dbm: Some(-85.0),
            ss_sinr_db: Some(14.5),
            ..Cesq::default()
        }
    );
    let p: PdpContext = serde_json::from_str(r#"{"cid":1,"apn":"x","active":true}"#).unwrap();
    assert_eq!(
        p,
        PdpContext {
            cid: 1,
            apn: "x".into(),
            active: true,
            ..PdpContext::default()
        }
    );
}

fn j<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap()
}
