//! Ports of the Go package's tests, plus the whole `profiles/**/*.test.yaml`
//! suite and checks of the JSON the API serves.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use serde_json::{Map, Value, json};

use crate::yaml_json::yaml_to_json;
use crate::*;

/// Decodes a YAML profile (test helper; the library's own YAML loading is
/// behind the `yaml` feature).
fn decode(src: &str) -> Result<Profile, Error> {
    decode_json(yaml_to_json(src).map_err(Error::Load)?, "t.yaml")
}

/// Decodes and resolves one profile on its own.
fn registry_of(src: &str) -> Result<Registry, Error> {
    Registry::new([decode(src)?])
}

/// Runs a future that is ready at once (canned answers).
fn now<F: Future>(f: F) -> F::Output {
    match pin!(f).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("future did not finish at once"),
    }
}

fn canned(pairs: &[(&str, &str)]) -> Canned {
    pairs.iter().map(|(k, v)| (*k, *v)).collect()
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

fn profiles_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../profiles")
}

fn files_under(dir: &Path, suffix: &str, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            files_under(&p, suffix, out);
        } else if p.to_string_lossy().ends_with(suffix) {
            out.push(p);
        }
    }
}

#[test]
fn every_builtin_profile_loads_and_checks() {
    let raw = builtin_profiles().unwrap();
    let mut on_disk = Vec::new();
    files_under(&profiles_dir(), ".yaml", &mut on_disk);
    on_disk.retain(|p| !p.to_string_lossy().ends_with(".test.yaml"));
    assert_eq!(raw.len(), on_disk.len(), "every profile file is embedded");
    assert!(raw.iter().any(|p| p.file == "quectel/rm520n.yaml"));
    let reg = Registry::builtin().unwrap_or_else(|e| panic!("built-in profiles do not load:\n{e}"));
    assert_eq!(reg.all().count(), raw.len());
    // The embedded JSON is what the YAML route gives at run time.
    for path in &on_disk {
        let rel = path.strip_prefix(profiles_dir()).unwrap().to_string_lossy().replace('\\', "/");
        let from_yaml = decode_json(yaml_to_json(&std::fs::read_to_string(path).unwrap()).unwrap(), &rel).unwrap();
        let embedded = raw.iter().find(|p| p.file == rel).unwrap();
        assert_eq!(format!("{from_yaml:?}"), format!("{embedded:?}"), "{rel}");
    }
}

/// Every `*.test.yaml` case passes, and every module profile has a test file.
#[test]
fn all_test_files_pass() {
    let reg = Registry::builtin().unwrap();
    let mut files = Vec::new();
    files_under(&profiles_dir(), ".test.yaml", &mut files);
    let mut tested = BTreeSet::new();
    let mut failures = Vec::new();
    let mut cases = 0;
    for path in &files {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let doc = yaml_to_json(&std::fs::read_to_string(path).unwrap()).unwrap_or_else(|e| panic!("{name}: {e}"));
        let tf = TestFile::from_json(doc).unwrap_or_else(|e| panic!("{name}: {e}"));
        let results = reg.run_test_file(&tf).unwrap_or_else(|e| panic!("{name}: {e}"));
        tested.insert(tf.profile.clone());
        for r in results {
            cases += 1;
            for p in &r.problems {
                failures.push(format!("{name} / {}: {p}", r.name));
            }
        }
    }
    assert!(failures.is_empty(), "{} problems:\n{}", failures.len(), failures.join("\n"));
    assert_eq!(cases, 108, "number of recorded cases");
    for p in reg.all() {
        if !p.is_abstract && p.kind == "module" {
            assert!(tested.contains(&p.id), "profile {} ({}) has no .test.yaml", p.id, p.file);
        }
    }
}

/// The runner reports wrong expectations (so a green suite means something).
#[test]
fn runner_catches_wrong_expectations() {
    let reg = Registry::builtin().unwrap();
    let tf = TestFile::from_json(
        yaml_to_json(
            r#"profile: quectel-rm520n
cases:
  - {name: wrong value, feature: usb_mode, answers: {AT+QCFG="usbnet": "+QCFG: \"usbnet\",0\nOK"}, records: [{value: 1}]}
  - {name: missing record, feature: usb_mode, answers: {AT+QCFG="usbnet": "OK"}, records: [{value: 0}]}
  - {name: errors, feature: usb_mode, answers: {}, errors: 0}
  - {name: derived, feature: serving_cell, answers: {}, derived: {mode: SA}, errors: 1}
  - {name: commands, feature: usb_mode, params: {value: 1}, commands: ["AT+X"]}
  - {name: refused, feature: usb_mode, params: {value: 1}, error: true}
  - {name: not refused, feature: usb_mode, params: {value: 9}}
  - {name: wizard, feature: ims, answers: {AT+QCFG="ims": "+QCFG: \"ims\",1,0\nOK"}, wizard: fix}
  - {name: fix, feature: ims, answers: {}, wizard: unknown, commands: ["AT+X"]}
  - {name: good, feature: usb_mode, answers: {AT+QCFG="usbnet": "+QCFG: \"usbnet\",0\nOK"}, records: [{value: "0"}]}
"#,
        )
        .unwrap(),
    )
    .unwrap();
    let results = reg.run_test_file(&tf).unwrap();
    let failed: Vec<_> = results.iter().filter(|r| !r.passed()).map(|r| r.name.as_str()).collect();
    assert_eq!(
        failed,
        ["wrong value", "missing record", "errors", "derived", "commands", "refused", "not refused", "wizard", "fix"]
    );
    let bad = TestFile { profile: "nope".into(), ..Default::default() };
    assert_eq!(reg.run_test_file(&bad), Err(Error::UnknownProfile("nope".into())));
    assert!(TestFile::from_json(json!({"profile": "x", "casez": []})).is_err(), "strict");
}

#[test]
fn bare_data_line_rule() {
    let reg = registry_of(
        r#"schema: 1
id: t
features:
  cell:
    query:
      - cmd: AT+GTCCINFO?
        lines:
          - {when: {0: "1", 1: "4"}, fields: [_, _, mcc:str, mnc:str, tac:hex, cell_id:hex, arfcn:hex, pci:hex, band:fibocom_band], set: {rat: LTE}}
"#,
    )
    .unwrap();
    let answers = canned(&[(
        "AT+GTCCINFO?",
        "+GTCCINFO:\nLTE service cell:\n1,4,460,01,4F50,52BF337,672,1E4,103,100,44,63,63,24\nOK",
    )]);
    let res = now(reg.get("t").unwrap().query(&answers, "cell")).unwrap();
    assert_eq!(res.records.len(), 1, "{res:?}");
    let r = &res.records[0];
    assert_eq!((&r["band"], &r["arfcn"], &r["pci"], &r["mnc"]), (&json!(3), &json!(1650), &json!(484), &json!("01")));
}

#[test]
fn bad_field_loses_only_itself() {
    // The FM650 puts the plain band number where the FM160 puts a Fibocom
    // code: the band cannot be read, the signal after it still is.
    let reg = registry_of(
        r#"schema: 1
id: t
features:
  cell:
    query:
      - cmd: AT+GTCCINFO?
        lines:
          - {when: {0: "1", 1: "4"}, fields: [_, _, mcc:str, mnc:str, tac:hex, cell_id:hex, arfcn:hex, pci:hex, band:fibocom_band, _, sinr:int*0.5, _, rsrp:int-141, rsrq:int*0.5-20]}
"#,
    )
    .unwrap();
    let answers = canned(&[("AT+GTCCINFO?", "+GTCCINFO:\nLTE service cell:\n1,4,460,00,8103,E137BC3,514,1AB,3,100,-2,44,44,11\nOK")]);
    let res = now(reg.get("t").unwrap().query(&answers, "cell")).unwrap();
    assert_eq!(res.records.len(), 1, "{res:?}");
    let r = &res.records[0];
    assert!(r.get("band").is_none(), "{r:?}");
    assert_eq!((&r["pci"], &r["sinr"], &r["rsrp"], &r["rsrq"]), (&json!(427), &json!(-1), &json!(-97), &json!(-14.5)));
    assert_eq!(res.errors.len(), 1, "{res:?}");
    assert!(res.errors[0].contains("unknown band code 3"), "{res:?}");
}

#[test]
fn fixed_records() {
    let reg = registry_of(
        "schema: 1\nid: t\nfeatures:\n  bands:\n    query:\n      - records:\n          - {kind: supported, rat: lte, bands: [1, 3]}\n",
    )
    .unwrap();
    let p = reg.get("t").unwrap();
    let mut res = now(p.query(&Canned::default(), "bands")).unwrap();
    assert_eq!(res.records, vec![obj(json!({"kind": "supported", "rat": "lte", "bands": [1, 3]}))]);
    assert!(res.errors.is_empty());
    res.records[0].insert("kind".into(), "changed".into()); // callers get a copy
    assert_eq!(now(p.query(&Canned::default(), "bands")).unwrap().records[0]["kind"], "supported");
    for bad in [
        "      - records: [{a: 1}]\n        cmd: \"\"\n        parser: fibocom_gtact\n",
        "      - cmd: AT+X\n        records: [{a: 1}]\n",
        "      - cmd: \"\"\n",
    ] {
        let src = format!("schema: 1\nid: t\nfeatures:\n  f:\n    query:\n{bad}");
        assert!(registry_of(&src).is_err(), "accepted:\n{bad}");
    }
}

#[test]
fn voice_section() {
    let reg = Registry::builtin().unwrap();
    for (id, audio) in [
        ("quectel-rm520n", "none"),
        ("quectel-rm500q", "uac_at"),
        ("dji-qdc507", "root_uac_route"),
        ("fibocom-fm150", "root_program"),
    ] {
        let v = reg.get(id).and_then(|p| p.voice.as_ref());
        assert_eq!(v.map(|v| v.audio.as_str()), Some(audio), "{id}");
    }
    let v = reg.get("dji-qdc507").unwrap().voice.as_ref().unwrap();
    assert_eq!((v.hangup.as_str(), v.dtmf.as_str()), ("ATH", r#"AT+VTS="{digit}""#));
    // The template's own settings land in params.
    let q = reg.get("quectel-rm500q").unwrap().voice.as_ref().unwrap();
    assert_eq!(q.params["usb_audio_field"], json!(7));
    assert_eq!(q.params["check"]["want"], json!("+QPCMV: 1,2"));
    for bad in ["voice: {audio: speaker}", "voice: {audio: none, dtmf: AT+VTS=1}", "voice: {audio: none, hangup: CHUP}"]
    {
        assert!(registry_of(&format!("schema: 1\nid: t\n{bad}\n")).is_err(), "accepted {bad}");
    }
}

#[test]
fn matching() {
    let reg = Registry::builtin().unwrap();
    let id = |p: Option<&std::sync::Arc<Profile>>| p.map(|p| p.id.clone());
    assert_eq!(id(reg.match_device(0x2c7c, 0x0801, "RM520N-GL")).as_deref(), Some("quectel-rm520n"));
    assert_eq!(id(reg.match_device(0, 0, "RM520N-GL")).as_deref(), Some("quectel-rm520n"), "tty");
    assert_eq!(id(reg.match_device(0x2c7c, 0x0801, "EC25")), None, "wrong model");
    assert_eq!(id(reg.match_device(0x1234, 0x5678, "")), None, "unknown device");
    let (p, m) = reg.lookup_usb(0x2c7c, 0x0801).unwrap();
    assert_eq!((p.id.as_str(), m.unwrap().at_interface), ("quectel-rm520n", Some(2)));
    assert!(reg.get("quectel-qualcomm").is_some_and(|p| p.is_abstract), "abstract base");
    // DJI QDC507: its own ID and, after AT+QCFG="usbcfg", Quectel's EC25
    // ID. A real EC25 on that ID must not get the DJI profile.
    for (vid, pid) in [(0x2ca3, 0x4006), (0x2c7c, 0x0125)] {
        assert_eq!(id(reg.match_device(vid, pid, "QDC507")).as_deref(), Some("dji-qdc507"), "{vid:04x}:{pid:04x}");
    }
    assert_eq!(id(reg.match_device(0x2c7c, 0x0125, "EC25")), None);
    let (_, m) = reg.lookup_usb(0x2c7c, 0x0125).unwrap();
    let m = m.unwrap();
    assert!(!m.shared.is_empty() && m.at_interface == Some(2), "{m:?}");
}

/// Inside the module the capability only has AT+CGMM: VID/PID are 0.
#[test]
fn matching_by_model_only() {
    let reg = Registry::builtin().unwrap();
    for (model, want) in [
        ("RM520N-GL", "quectel-rm520n"),
        ("RM530N-GL", "quectel-rm520n"),
        ("RM500Q-GL", "quectel-rm500q"),
        ("RM502Q-AE", "quectel-rm500q"),
        ("RM500U-CN", "quectel-rm500u"),
        ("FM150-AE", "fibocom-fm150"),
        ("FM160-CN", "fibocom-fm160"),
        ("FM650-CN", "fibocom-fm650"),
        ("QDC507", "dji-qdc507"),
    ] {
        assert_eq!(reg.match_model(model).map(|p| p.id.as_str()), Some(want), "{model}");
    }
    assert!(reg.match_model("EC25").is_none());
    assert!(reg.match_model("").is_none());
    // USB IDs alone (no model yet) also pick the module.
    assert_eq!(reg.match_device(0x2cb7, 0x0a05, "").map(|p| p.id.as_str()), None, "model regex needs a model");
}

#[test]
fn validation_catches_mistakes() {
    let bad = [
        "schema: 1\nid: x\nfeatures: {a: {query: [{cmd: AT, lines: [{prefix: '+A:', fields: [v=nope]}]}]}}",
        "schema: 1\nid: x\nfeatures: {a: {set: {default: 'AT+X={v}'}}}",
        "schema: 1\nid: x\nfeaturez: {}",
        "schema: 2\nid: x",
        "schema: 1\nid: x\nmatch: {usb: [2c7c-0801]}",
        "schema: 1\nid: x\nfeatures: {a: {set: {default: 'rm -rf /'}}}",
        "schema: 1\nid: x\nfeatures: {a: {query: [{cmd: AT, lines: [{prefix: '+A:', fields: ['v:int*x']}]}]}}",
        // wizard: fix must be a set variant, ok fields must exist, params must fit
        "schema: 1\nid: x\nfeatures: {a: {set: {on: 'AT+A=1'}, wizard: {fix: off}}}",
        "schema: 1\nid: x\nfeatures: {a: {query: [{cmd: AT+A?, lines: [{prefix: '+A:', fields: [v:int]}]}], set: {on: 'AT+A=1'}, wizard: {ok: {w: 1}, fix: on}}}",
        "schema: 1\nid: x\nfeatures: {a: {set: {on: 'AT+A={v}'}, params: {v: {type: int, values: [1]}}, wizard: {fix: on, params: {v: 2}}}}",
        "schema: 1\nid: x\nfeatures: {a: {set: {on: 'AT+A=1'}, wizard: {ok: {v: 1}, fix: on}}}",
        // more of the Go checks
        "schema: 1\nid: X\n",
        "schema: 1\nid: x\nkind: router\n",
        "schema: 1\nid: x\nmatch: {model: '('}\n",
        "schema: 1\nid: x\nusb_modes: [{value: 1}, {value: 1}]\n",
        "schema: 1\nid: x\nusb_modes: [{value: 1, pid: 'zz'}]\n",
        "schema: 1\nid: x\nusb_modes: [{value: 1}]\nusb_prefer: {macos: 2}\n",
        "schema: 1\nid: x\nguards: [{match: '^AT', level: maybe}]\n",
        "schema: 1\nid: x\nfeatures: {a: {set: {d: 'AT+A={v}'}, params: {v: {type: float}}}}",
        "schema: 1\nid: x\nfeatures: {a: {set: {d: 'AT+A={v}'}, params: {v: {type: int, from: usb_modes}}}}",
        "schema: 1\nid: x\nfeatures: {a: {source: hearsay}}",
        "schema: 1\nid: x\nfeatures: {a: {level: scary}}",
        "schema: 1\nid: x\nfeatures: {a: {query: [{cmd: AT, parser: nope}]}}",
        "schema: 1\nid: x\nfeatures: {a: {query: [{cmd: AT, lines: [{fields: [v]}]}]}}",
        "schema: 1\nid: x\nfeatures: {a: {timeout: 5}}",
        "schema: 1\nid: x\nfeatures: {a: {doc: x, doc: y}}",
        "schema: 1\nid: x\nextends: nobody\n",
    ];
    for src in bad {
        assert!(registry_of(src).is_err(), "accepted:\n{src}");
    }
    // Loops in extends.
    let a = decode("schema: 1\nid: a\nextends: b\n").unwrap();
    let b = decode("schema: 1\nid: b\nextends: a\n").unwrap();
    let err = Registry::new([a, b]).unwrap_err();
    assert!(err.to_string().contains("extends loop"), "{err}");
}

#[test]
fn user_override() {
    let user = decode(
        r#"schema: 1
id: quectel-rm520n
name: patched by user
extends: quectel-qualcomm
match: {usb: ["2c7c:0801"], model: "RM520N"}
usb_modes: [{value: 1, name: ECM, net: ecm, pid: "0801", at_interface: 2}]
"#,
    )
    .unwrap();
    let reg = Registry::with_user(vec![user]).unwrap();
    let p = reg.get("quectel-rm520n").unwrap();
    assert_eq!(p.name, "patched by user");
    assert!(
        p.features.contains_key("serving_cell") && !p.features.contains_key("auto_dial"),
        "{:?}",
        p.feature_names()
    );
    // The override is what matching finds.
    assert_eq!(reg.match_model("RM520N-GL").unwrap().name, "patched by user");
}

#[test]
fn extends_merges_and_removes() {
    let base = decode(
        "schema: 1\nid: base\nabstract: true\nsources: [a]\ninvalid: ['255']\nenums: {e: {0: x}}\nusb_modes: [{value: 1, pid: '0001'}]\nusb_prefer: {macos: 1}\nnotes: base notes\nfeatures:\n  keep: {set: {d: AT+K}}\n  drop: {set: {d: AT+D}}\n",
    )
    .unwrap();
    let child = decode(
        "schema: 1\nid: child\nextends: base\nsources: [b]\nmatch: {model: C1}\nfeatures:\n  drop: null\n  own: {set: {d: AT+O}}\n",
    )
    .unwrap();
    let reg = Registry::new([base, child]).unwrap();
    let c = reg.get("child").unwrap();
    assert_eq!(c.sources, ["a", "b"]);
    assert_eq!(c.invalid, ["255"]);
    assert_eq!(c.feature_names(), ["keep", "own"]);
    assert_eq!(c.usb_modes.len(), 1);
    assert_eq!(c.usb_prefer["macos"], 1);
    assert_eq!(c.notes, "base notes");
    assert!(!c.is_abstract);
    assert!(reg.get("base").unwrap().is_abstract);
    assert_eq!(reg.match_model("C1").unwrap().id, "child");
}

#[test]
fn lenient_registry_keeps_the_good_ones() {
    let good = decode("schema: 1\nid: good\n").unwrap();
    let bad = decode("schema: 1\nid: bad\nfeatures: {a: {level: scary}}\n").unwrap();
    let child = decode("schema: 1\nid: child\nextends: bad\n").unwrap();
    let (reg, problems) = Registry::new_lenient([good, bad, child]);
    assert!(reg.get("good").is_some() && reg.get("bad").is_none() && reg.get("child").is_none());
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems.iter().any(|p| p.starts_with("t.yaml: extends: t.yaml: a: bad level")), "{problems:?}");
}

#[test]
fn yaml_isms_read_like_go() {
    let p = decode(
        r#"schema: 1
id: t
abstract: no
match: {usb: ["2C7C:0801"]}
usb_modes: [{value: 0, pid: 0104, adb: yes}]
enums: {bw: {0: 1.4, 1: 3}}
features:
  f:
    verified: on
    timeout: 1m30s
    query:
      - cmd: AT+F?
        timeout: 2s
        lines: [{prefix: "+F:", when: {0: 1}, fields: [_, bw=bw]}]
    set: {"on": AT+F=1, multi: [AT+A, AT+B]}
    wizard: {fix: on}
"#,
    )
    .unwrap();
    assert!(!p.is_abstract);
    assert_eq!(p.usb_modes[0].pid, "0104", "leading zero kept");
    assert!(p.usb_modes[0].adb);
    let f = &p.features["f"];
    assert!(f.verified);
    assert_eq!(f.timeout, Some(std::time::Duration::from_secs(90)));
    assert_eq!(f.query[0].timeout, Some(std::time::Duration::from_secs(2)));
    assert_eq!(f.query[0].lines[0].when[&0], "1");
    assert_eq!(f.set["on"], ["AT+F=1"]);
    assert_eq!(f.set["multi"], ["AT+A", "AT+B"]);
    assert_eq!(f.wizard.as_ref().unwrap().fix, "on");
    let reg = Registry::new([p]).unwrap();
    let res = now(reg.get("t").unwrap().query(&canned(&[("AT+F?", "+F: 1,0\nOK")]), "f")).unwrap();
    assert_eq!(res.records, vec![obj(json!({"bw": 1.4}))]);
}

#[test]
fn queries_report_failures_and_derive() {
    let reg = Registry::builtin().unwrap();
    let p = reg.get("quectel-rm520n").unwrap();
    let res = now(p.query(&Canned::default(), "serving_cell")).unwrap();
    assert!(res.records.is_empty());
    assert_eq!(res.errors, [r#"AT+QENG="servingcell": ERROR"#]);
    assert_eq!(res.derived, Some(obj(json!({"mode": "none"}))));
    assert_eq!(now(p.query(&Canned::default(), "reboot")), Err(Error::NoFeature("reboot".into())));
    assert_eq!(now(p.query(&Canned::default(), "nope")), Err(Error::NoFeature("nope".into())));
}

#[test]
fn query_future_is_send() {
    fn send<T: Send>(_: T) {}
    let reg = Registry::builtin().unwrap();
    let p = reg.get("quectel-rm520n").unwrap();
    let c = Canned::default();
    send(p.query(&c, "serving_cell"));
}

#[test]
fn set_commands() {
    let reg = Registry::builtin().unwrap();
    let p = reg.get("quectel-rm520n").unwrap();
    let set = |name: &str, variant: &str, params: Value| p.build_set(name, variant, &obj(params));
    assert_eq!(set("usb_mode", "", json!({"value": 1})).unwrap(), [r#"AT+QCFG="usbnet",1"#]);
    assert!(matches!(set("usb_mode", "", json!({"value": 9})), Err(Error::BadRequest(_))));
    assert!(
        matches!(set("bands", "", json!({"bands": [1]})), Err(Error::BadRequest(m)) if m.contains("choose a variant"))
    );
    assert!(matches!(set("bands", "xx", json!({})), Err(Error::BadRequest(m)) if m.contains("no variant")));
    assert!(
        matches!(set("bands", "lte", json!({})), Err(Error::BadRequest(m)) if m.contains("missing parameter bands"))
    );
    assert!(matches!(set("bands", "lte", json!({"bands": null})), Err(Error::BadRequest(_))), "null = not given");
    assert!(matches!(set("temperature", "", json!({})), Err(Error::NoFeature(_))), "query only");
    assert!(matches!(set("nope", "", json!({})), Err(Error::NoFeature(_))));
    // text parameters stay inside their quotes
    let apn = |user: &str| {
        set("apn_auth", "", json!({"cid": 1, "pdp": 3, "apn": "a", "username": user, "password": "", "auth": 1}))
    };
    assert_eq!(apn("me@x").unwrap(), [r#"AT+QICSGP=1,3,"a","me@x","",1"#]);
    assert!(apn("a\";AT+CFUN=0").is_err());
    assert!(apn(&"x".repeat(65)).is_err());
    // Fibocom: offset and band codes
    let fm = reg.get("fibocom-fm160").unwrap();
    assert_eq!(fm.build_set("sim_slot", "", &obj(json!({"slot": "2"}))).unwrap(), ["AT+GTDUALSIM=1"]);
    assert_eq!(fm.variants("bands"), ["all", "lock", "reset"]);
    assert!(fm.variants("nope").is_empty());
    // Board setup steps are features named setup.<name>.
    let board = reg.boards()[0];
    assert_eq!(board.build_set("setup.airplane_pin", "", &Map::new()).unwrap(), ["AT+GTFMODE=1"]);
    assert_eq!(board.variants("setup.airplane_pin"), ["default"]);
}

#[test]
fn plans_judge_risk() {
    use modemist_at::guard::Level;
    let reg = Registry::builtin().unwrap();
    let fm = reg.get("fibocom-fm150").unwrap();
    let plan = fm.plan_set("usb_mode", "", &obj(json!({"value": 20}))).unwrap();
    assert_eq!(plan.commands, ["AT+GTUSBMODE=20"]);
    assert_eq!(plan.risk.level, Level::Danger);
    assert!(plan.reboot);
    let plan = fm.plan_set("network_mode", "auto", &Map::new()).unwrap();
    assert_eq!(plan.risk.level, Level::None);
    let plan = fm.plan_set("reboot", "", &Map::new()).unwrap();
    assert!(plan.may_not_answer && plan.timeout == Some(std::time::Duration::from_secs(5)));
    let q = reg.get("quectel-rm500q").unwrap();
    let plan = q.plan_set("usb_mode", "", &obj(json!({"value": 3}))).unwrap();
    assert_eq!(plan.risk.level, Level::Danger, "{:?}", plan.risk);
    let u = reg.get("quectel-rm500u").unwrap();
    assert_eq!(u.check("AT+QDOWNLOAD=1").level, Level::Danger, "profile guard");
    assert_eq!(u.plan_set("bands", "reset", &Map::new()).unwrap().risk.level, Level::Warn, "feature level");
}

#[test]
fn wizard_helpers() {
    let reg = Registry::builtin().unwrap();
    let p = reg.get("quectel-rm520n").unwrap();
    assert_eq!(p.wizard_features(), ["auto_dial", "ims", "network_mode", "urc_port"]);
    assert_eq!(p.wizard_fix_commands("ims").unwrap(), [r#"AT+QCFG="ims",1"#]);
    assert!(p.wizard_fix_commands("temperature").is_err());
    let res = QueryResult { feature: "ims".into(), records: vec![obj(json!({"setting": 1}))], ..Default::default() };
    assert_eq!(p.wizard_check("ims", &res), WizardVerdict::Ok);
    assert_eq!(p.wizard_check("temperature", &res), WizardVerdict::Unknown);
    assert_eq!(serde_json::to_value(WizardVerdict::Fix).unwrap(), json!("fix"));
    let mode = p.usb_mode_by_value(&json!(1)).unwrap();
    assert_eq!(mode.name, "ECM");
    assert_eq!(p.usb_mode_by_value(&json!("3")).unwrap().name, "RNDIS");
    assert!(p.usb_mode_by_value(&json!(7)).is_none());
    let board = reg.get("modiq-mq5").unwrap();
    assert_eq!(board.setup_for("fibocom-fm650").keys().collect::<Vec<_>>(), [&"airplane_pin"]);
    assert!(board.setup_for("quectel-rm520n").is_empty());
}

#[test]
fn canned_answers() {
    let c = canned(&[("AT+A", "\r\n+A: 1\r\n\r\nOK\r\n"), ("AT+B", "")]);
    let r = c.respond("AT+A");
    assert_eq!((r.lines.as_slice(), r.fin.as_str()), (&["+A: 1".to_string()][..], "OK"));
    assert_eq!(c.respond("AT+B").fin, "OK");
    assert_eq!(c.respond("AT+C").fin, "ERROR");
}

#[test]
fn json_shapes() {
    let reg = Registry::builtin().unwrap();
    let p = reg.get("fibocom-fm150").unwrap();
    let list = serde_json::to_value(p.feature_list()).unwrap();
    assert_eq!(
        list["profile"],
        json!({"id": "fibocom-fm150", "name": "Fibocom FM150 / FG150", "file": "fibocom/fm150.yaml"})
    );
    assert_eq!(
        list["usb_modes"][0],
        json!({"value": 17, "name": "RMNET + ADB", "net": "qmi", "pid": "0104", "at_interface": 2, "adb": true, "source": "manual"})
    );
    assert_eq!(list["usb_modes"][2]["no_at"], json!(true));
    assert_eq!(list["usb_prefer"]["windows"], json!(29));
    let features = list["features"].as_array().unwrap();
    let names: Vec<_> = features.iter().map(|f| f["name"].as_str().unwrap()).collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted);
    let sim = features.iter().find(|f| f["name"] == "sim_slot").unwrap();
    assert_eq!(
        sim,
        &json!({"name": "sim_slot", "doc": p.features["sim_slot"].doc, "source": "manual", "verified": false,
                "query": true, "variants": ["default"], "saved": true,
                "params": {"slot": {"type": "int", "values": [1, 2], "offset": -1}}})
    );
    let bands = features.iter().find(|f| f["name"] == "bands").unwrap();
    assert_eq!(bands["params"]["bands"], json!({"type": "list", "join": ",", "encode": "fibocom_bands"}));
    assert_eq!(bands["level"], "warn");
    let reboot = features.iter().find(|f| f["name"] == "reboot").unwrap();
    assert_eq!(reboot["query"], json!(false));
    assert!(reboot.get("params").is_none() && reboot.get("reboot").is_none());
    // Results: records always a list, optional parts left out.
    let r = QueryResult { feature: "x".into(), ..Default::default() };
    assert_eq!(serde_json::to_value(&r).unwrap(), json!({"feature": "x", "records": []}));
    let q = reg.get("quectel-rm520n").unwrap();
    let ranged = &q.features["apn_auth"].params["cid"];
    assert_eq!(serde_json::to_value(ranged).unwrap(), json!({"type": "int", "min": 1, "max": 15}));
    assert_eq!(serde_json::to_value(FeatureList::default()).unwrap(), json!({"features": []}));
}

#[cfg(feature = "yaml")]
mod yaml_feature {
    use super::*;

    #[test]
    fn load_dir_reads_profiles_and_skips_tests() {
        let loaded = load_dir(&profiles_dir()).unwrap();
        assert_eq!(loaded.len(), builtin_profiles().unwrap().len());
        assert!(loaded.iter().all(|p| p.file.ends_with(".yaml") && !p.file.ends_with(".test.yaml")));
        assert!(loaded.iter().any(|p| p.file.ends_with("quectel/rm520n.yaml")), "file is the full path");
        assert!(load_dir(&profiles_dir().join("no-such-dir")).unwrap().is_empty());
    }

    #[test]
    fn decode_files() {
        let tf = decode_test_file(&std::fs::read(profiles_dir().join("quectel/rm520n.test.yaml")).unwrap()).unwrap();
        assert_eq!((tf.profile.as_str(), tf.cases.len()), ("quectel-rm520n", 34));
        assert!(
            decode_yaml(b"schema: 1\nid: x\nbogus: 1\n", "x.yaml").unwrap_err().to_string().starts_with("x.yaml: ")
        );
        assert!(decode_yaml(b"", "x.yaml").is_err());
        assert!(default_dir().unwrap().ends_with("Modemist/profiles"));
    }

    #[test]
    fn user_dir_overrides_builtin() {
        let dir = std::env::temp_dir().join(format!("modemist-profile-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("mine")).unwrap();
        std::fs::write(
            dir.join("mine/rm520n.yaml"),
            "schema: 1\nid: quectel-rm520n\nname: mine\nextends: quectel-qualcomm\nmatch: {model: RM520N}\nusb_modes: [{value: 1}]\n",
        )
        .unwrap();
        std::fs::write(dir.join("mine/rm520n.test.yaml"), "not: [a profile").unwrap();
        let reg = Registry::with_user_dir(&dir);
        std::fs::write(dir.join("broken.yaml"), "schema: 1\nid: b\nfeaturez: {}\n").unwrap();
        let broken = load_dir(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        let reg = reg.unwrap();
        assert_eq!(reg.match_model("RM520N-GL").unwrap().name, "mine");
        assert!(matches!(broken, Err(Error::Invalid(p)) if p.len() == 1 && p[0].contains("featurez")));
    }
}

#[test]
fn shareable_between_threads() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Registry>();
    send_sync::<Profile>();
    send_sync::<QueryResult>();
    send_sync::<Error>();
}

/// install: files must be plain relative paths with sane modes and hashes;
/// a sound section needs its helper and a tcp:// stream; urc_port must name
/// a variant of the profile's urc_port feature.
#[test]
fn install_section_checks() {
    let base = r#"
schema: 1
id: t-install
name: T
match: {usb: ["1234:5678"]}
features:
  urc_port:
    doc: d
    source: manual
    query:
      - cmd: AT+X
        lines: [{prefix: "+X:", fields: [port:str]}]
    set:
      all: AT+X=all
install:
  at: /dev/smd9
"#;
    let check = |extra: &str| {
        let text = format!("{base}{extra}");
        registry_of(&text).map(|_| ()).map_err(|e| e.to_string())
    };
    check("").unwrap();
    check("  urc_port: all\n  files:\n    - {kit: a/b, to: voice/b, mode: \"755\"}\n  sound: {helper: [x], stream: \"tcp://127.0.0.1:1\"}\n  usb_audio_off: {command: AT+QCFG=\"USBCFG\", field: 7}\n").unwrap();
    for (extra, want) in [
        ("  files:\n    - {kit: /etc/passwd, to: voice/p}\n", "relative"),
        ("  files:\n    - {kit: a, to: ../../etc/x}\n", "relative"),
        ("  files:\n    - {kit: a, to: b, mode: \"999\"}\n", "bad mode"),
        ("  files:\n    - {kit: a, to: b, sha256: xyz}\n", "sha256"),
        ("  sound: {helper: [], stream: \"tcp://127.0.0.1:1\"}\n", "helper"),
        ("  sound: {helper: [x], stream: /dev/x}\n", "stream"),
        ("  urc_port: usbat\n", "urc_port"),
        ("  usb_audio_off: {command: AT+QCFG=\"USBCFG\", field: 0}\n", "usb_audio_off.field"),
        ("  usb_audio_off:\n    command: 'AT+QCFG=\"USBCFG\",0x1,0x2'\n    field: 7\n", "usb_audio_off.command"),
    ] {
        let e = check(extra).unwrap_err();
        assert!(e.contains(want), "{extra:?}: {e}");
    }
}
