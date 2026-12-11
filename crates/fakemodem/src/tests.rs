use super::*;
use crate::fakeusb::{FakeBus, FakeDevice, with_imei};
use tokio::io::DuplexStream;
use tokio::time::timeout;

/// A test client: writes commands, reads lines.
struct Term {
    s: DuplexStream,
    buf: String,
}

const FINALS: &[&str] = &["OK", "ERROR", "NO CARRIER", "BUSY"];

fn is_final(l: &str) -> bool {
    FINALS.contains(&l) || l.starts_with("+CMS ERROR") || l.starts_with("+CME ERROR")
}

impl Term {
    fn open(m: &Modem) -> Term {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let m = m.clone();
        tokio::spawn(async move {
            let _ = m.serve(server).await;
        });
        Term {
            s: client,
            buf: String::new(),
        }
    }

    async fn write(&mut self, b: &[u8]) {
        self.s.write_all(b).await.unwrap();
    }

    async fn fill(&mut self, secs: f64) -> bool {
        let mut b = [0u8; 4096];
        match timeout(Duration::from_secs_f64(secs), self.s.read(&mut b)).await {
            Ok(Ok(0)) | Err(_) => false,
            Ok(Ok(n)) => {
                self.buf.push_str(&String::from_utf8_lossy(&b[..n]));
                true
            }
            Ok(Err(e)) => panic!("read: {e}"),
        }
    }

    /// Complete lines read until one satisfies `stop` (included).
    async fn lines_until(&mut self, stop: impl Fn(&str) -> bool) -> Vec<String> {
        let mut out = Vec::new();
        loop {
            while let Some(i) = self.buf.find("\r\n") {
                let l: String = self.buf.drain(..i + 2).collect();
                let l = l.trim_end_matches("\r\n").to_string();
                if l.is_empty() {
                    continue;
                }
                let done = stop(&l);
                out.push(l);
                if done {
                    return out;
                }
            }
            assert!(
                self.fill(3.0).await,
                "no more data; got {out:?}, buffer {:?}",
                self.buf
            );
        }
    }

    /// Sends a command (echo off) and returns its answer up to the final
    /// result.
    async fn cmd(&mut self, c: &str) -> Vec<String> {
        self.write(format!("{c}\r").as_bytes()).await;
        self.lines_until(is_final).await
    }

    async fn quiet(mut self) -> Term {
        assert_eq!(self.cmd("ATE0").await.last().unwrap(), "OK");
        self.buf.clear();
        self
    }

    /// Waits for the "> " prompt of AT+CMGS.
    async fn prompt(&mut self) {
        loop {
            if let Some(i) = self.buf.find("> ") {
                self.buf.drain(..i + 2);
                return;
            }
            assert!(self.fill(3.0).await, "no prompt; buffer {:?}", self.buf);
        }
    }

    /// Nothing arrives within `secs`.
    async fn silent(&mut self, secs: f64) -> bool {
        !self.fill(secs).await && self.buf.is_empty()
    }
}

async fn term(m: &Modem) -> Term {
    Term::open(m).quiet().await
}

#[tokio::test]
async fn echo_canned_answers_and_errors() {
    let m = Modem::new();
    let mut t = Term::open(&m);
    t.write(b"AT\r").await;
    let mut b = [0u8; 64];
    let mut got = Vec::new();
    while !String::from_utf8_lossy(&got).contains("OK\r\n") {
        let n = t.s.read(&mut b).await.unwrap();
        got.extend_from_slice(&b[..n]);
    }
    assert_eq!(got, b"AT\r\r\nOK\r\n", "echo first, then the answer");
    let mut t = t.quiet().await;
    assert_eq!(
        t.cmd("ati").await,
        [
            "Quectel",
            "RM520N-GL",
            "Revision: RM520NGLAAR01A08M4G",
            "OK"
        ]
    );
    assert_eq!(t.cmd("AT+NOSUCH").await, ["ERROR"]);
    m.set("at+qtest", ["+QTEST: 1", "OK"]);
    assert_eq!(t.cmd("AT+QTEST").await, ["+QTEST: 1", "OK"]);
    assert_eq!(t.cmd("AT+CME").await, ["+CME ERROR: 10"]);
    assert_eq!(
        m.received(),
        ["AT", "ATE0", "ATI", "AT+NOSUCH", "AT+QTEST", "AT+CME"]
    );
    assert_eq!(
        t.cmd("AT+CRSM=176,12258,0,0,10").await[0],
        r#"+CRSM: 144,0,"98680021436587092143""#
    );
    m.set_iccid("8986001234567890123");
    assert_eq!(
        t.cmd("AT+CRSM=176,12258,0,0,10").await[0],
        r#"+CRSM: 144,0,"986800214365870921F3""#
    );
}

#[tokio::test]
async fn sms_deliver_list_read_delete() {
    let m = Modem::new();
    let mut t = term(&m).await;
    assert_eq!(t.cmd("AT+CMGL=4").await, ["+CMS ERROR: 302"], "text mode");
    assert_eq!(t.cmd("AT+CMGF=0").await, ["OK"]);
    assert_eq!(t.cmd("AT+CMGF?").await, ["+CMGF: 0", "OK"]);
    assert_eq!(t.cmd("AT+CNMI=2,1,0,0,0").await, ["OK"]);

    m.deliver_sms("+8613800138000", "Your verification code is 482913.")
        .unwrap();
    assert_eq!(t.lines_until(|_| true).await, [r#"+CMTI: "ME",0"#]);
    let long = "尊敬的客户，您本月套餐内通用流量已使用 80%。".repeat(3);
    m.deliver_sms("10086", &long).unwrap();
    assert_eq!(
        t.lines_until(|l| l.ends_with(",2")).await,
        [r#"+CMTI: "ME",1"#, r#"+CMTI: "ME",2"#]
    );
    assert_eq!(m.stored(), [0, 1, 2]);
    assert_eq!(
        t.cmd("AT+CPMS?").await,
        [r#"+CPMS: "ME",3,50,"ME",3,50,"ME",3,50"#, "OK"]
    );

    let l = t.cmd("AT+CMGL=4").await;
    assert_eq!(l.len(), 7);
    assert!(l[0].starts_with("+CMGL: 0,0,,"), "{l:?}");
    let msg = modemist_sms::decode_hex_pdu(&l[1]).unwrap();
    assert_eq!(msg.text, "Your verification code is 482913.");
    assert_eq!(msg.peer.value, "+8613800138000");
    assert_eq!(msg.service_center.value, "+8613800100500");
    assert_eq!(
        l[0],
        format!("+CMGL: 0,0,,{}", l[1].len() / 2 - 9),
        "length without the SMSC part"
    );
    let parts = [
        modemist_sms::decode_hex_pdu(&l[3]).unwrap(),
        modemist_sms::decode_hex_pdu(&l[5]).unwrap(),
    ];
    assert_eq!(modemist_sms::reassemble(&parts).unwrap().message.text, long);
    assert!(
        t.cmd("AT+CMGL=4").await[0].starts_with("+CMGL: 0,1,,"),
        "listing marks read"
    );

    let r = t.cmd("AT+CMGR=1").await;
    assert!(r[0].starts_with("+CMGR: 1,,"), "{r:?}");
    assert_eq!(r[1], l[3]);
    assert_eq!(t.cmd("AT+CMGR=9").await, ["+CMS ERROR: 321"]);
    assert_eq!(t.cmd("AT+CMGD=1,0").await, ["OK"]);
    assert_eq!(t.cmd("AT+CMGD=1").await, ["+CMS ERROR: 321"]);
    m.remove_stored(2);
    assert_eq!(m.stored(), [0]);

    assert_eq!(
        t.cmd(r#"AT+CPMS="SM","SM","SM""#).await,
        ["+CPMS: 0,50,0,50,0,50", "OK"]
    );
    assert_eq!(t.cmd("AT+CMGL=4").await, ["OK"], "SM is empty");
    assert_eq!(t.cmd(r#"AT+CPMS="XX""#).await, ["+CMS ERROR: 302"]);
    assert_eq!(
        t.cmd(r#"AT+CPMS="ME""#).await,
        ["+CPMS: 1,50,1,50,1,50", "OK"]
    );
    assert!(m.deliver_sms("10086", "").is_err());
}

#[tokio::test]
async fn sms_send_with_prompt() {
    let m = Modem::new();
    let mut t = term(&m).await;
    t.cmd("AT+CMGF=0").await;
    let parts = modemist_sms::encode_submit(&modemist_sms::SubmitOptions {
        destination: "10086".into(),
        text: "CXLL".into(),
        ..Default::default()
    })
    .unwrap();
    t.write(format!("AT+CMGS={}\r", parts[0].tpdu_length).as_bytes())
        .await;
    t.prompt().await;
    t.write(format!("{}\x1a", parts[0].hex).as_bytes()).await;
    assert_eq!(t.lines_until(is_final).await, ["+CMGS: 12", "OK"]);
    assert_eq!(m.sent(), [parts[0].hex.clone()]);
    let sent = modemist_sms::decode_hex_pdu(&m.sent()[0]).unwrap();
    assert_eq!(
        (sent.peer.value.as_str(), sent.text.as_str()),
        ("10086", "CXLL")
    );

    // ESC cancels; an empty message is not sent.
    t.write(b"AT+CMGS=10\r").await;
    t.prompt().await;
    t.write(b"00FF\x1b").await;
    assert_eq!(t.lines_until(is_final).await, ["OK"]);
    t.write(b"AT+CMGW=10\r").await;
    t.prompt().await;
    t.write(b"\x1a").await;
    assert_eq!(t.lines_until(is_final).await, ["OK"]);
    assert_eq!(m.sent().len(), 1);
    t.write(b"AT+CMGS=10\r").await;
    t.prompt().await;
    t.write(b"0011\x1a").await;
    assert_eq!(
        t.lines_until(is_final).await,
        ["+CMGS: 15", "OK"],
        "the reference counts every prompt"
    );
}

#[tokio::test]
async fn incoming_call_rings_until_answered() {
    let m = Modem::new();
    m.set_ring_every(Duration::from_millis(100));
    let mut t = term(&m).await;
    m.incoming_call("13800138000");
    let l = t.lines_until(|l| l.starts_with("+CLIP")).await;
    assert_eq!(l, ["RING", r#"+CLIP: "13800138000",129,"",0,"",0"#]);
    assert_eq!(
        t.lines_until(|l| l.starts_with("+CLIP")).await[0],
        "RING",
        "rings again"
    );
    assert_eq!(
        t.cmd("AT+CLCC").await,
        [r#"+CLCC: 1,1,4,0,0,"13800138000",129"#, "OK"]
    );
    assert_eq!(t.cmd("AT+VTS=1").await, ["ERROR"], "no active call");
    let l = t.cmd("ATA").await;
    assert_eq!(l.last().unwrap(), "OK");
    tokio::time::sleep(Duration::from_millis(150)).await;
    t.buf.clear();
    assert!(t.silent(0.3).await, "no more rings: {:?}", t.buf);
    assert_eq!(
        t.cmd("AT+CLCC").await,
        [r#"+CLCC: 1,1,0,0,0,"13800138000",129"#, "OK"]
    );
    assert_eq!(t.cmd("AT+VTS=1").await, ["OK"]);
    assert_eq!(t.cmd("AT+CHUP").await, ["OK"]);
    assert_eq!(t.cmd("AT+CLCC").await, ["OK"]);
    assert_eq!(t.cmd("ATA").await, ["NO CARRIER"]);

    // The caller gives up.
    m.incoming_call("10010");
    t.lines_until(|l| l.starts_with("+CLIP")).await;
    m.remote_hangup();
    assert_eq!(
        t.lines_until(|l| l == "NO CARRIER").await.last().unwrap(),
        "NO CARRIER"
    );
    assert_eq!(t.cmd("AT+CLCC").await, ["OK"]);
    m.remote_hangup();
    assert!(t.silent(0.2).await, "nothing to hang up: no URC");

    assert_eq!(t.cmd(r#"AT+FAKERING="10086""#).await, ["OK"]);
    assert_eq!(
        t.lines_until(|l| l.starts_with("+CLIP")).await,
        ["RING", r#"+CLIP: "10086",129,"",0,"",0"#]
    );
}

#[tokio::test]
async fn fakesms_delivers_a_message() {
    let m = Modem::new();
    let mut t = term(&m).await;
    assert_eq!(
        t.cmd(r#"AT+FakeSMS="+447700900123","See you at 7, "the usual" place""#)
            .await,
        ["OK"]
    );
    assert_eq!(t.lines_until(|_| true).await, [r#"+CMTI: "ME",0"#]);
    assert_eq!(m.stored(), [0]);
    assert_eq!(t.cmd(r#"AT+FAKESMS="10086""#).await, ["ERROR"]);
    assert_eq!(t.cmd(r#"AT+FAKESMS="","hi""#).await, ["ERROR"]);
}

#[tokio::test]
async fn fakesig_and_fakeslow() {
    let m = Modem::new();
    let mut t = term(&m).await;
    assert_eq!(t.cmd("AT+FAKESIG=-104,-15,3").await, ["OK"]);
    let qeng = t.cmd(r#"AT+QENG="servingcell""#).await;
    assert!(qeng[0].ends_with(",78,12,-104,-15,3,1,-"), "{qeng:?}");
    assert_eq!(
        t.cmd("AT+QRSRP").await[0],
        "+QRSRP: -104,-107,-110,-114,NR5G"
    );
    assert_eq!(t.cmd("AT+FAKESIG=-104").await, ["ERROR"]);

    assert_eq!(t.cmd(r#"AT+FAKESLOW="AT+CGMR",400"#).await, ["OK"]);
    let t0 = Instant::now();
    assert_eq!(t.cmd("AT+CGMR").await.last().unwrap(), "OK");
    assert!(t0.elapsed() >= Duration::from_millis(400));
    m.boot(); // kept across a restart
    let t0 = Instant::now();
    t.cmd("AT+CGMR").await;
    assert!(t0.elapsed() >= Duration::from_millis(400));
    assert_eq!(t.cmd(r#"AT+FAKESLOW="AT+CGMR",0"#).await, ["OK"]);
    let t0 = Instant::now();
    t.cmd("AT+CGMR").await;
    assert!(t0.elapsed() < Duration::from_millis(300));
    assert_eq!(t.cmd("AT+FAKESLOW=AT+CGMR,1").await, ["ERROR"]);
}

#[tokio::test]
async fn outgoing_calls() {
    let m = Modem::new();
    let mut t = term(&m).await;
    m.set_auto_answer(Duration::from_millis(400));
    assert_eq!(t.cmd("ATD10086;").await, ["OK"]);
    assert_eq!(
        t.cmd("AT+CLCC").await,
        [r#"+CLCC: 1,0,2,0,0,"10086",129"#, "OK"],
        "dialing"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        t.cmd("AT+CLCC").await[0],
        r#"+CLCC: 1,0,3,0,0,"10086",129"#,
        "alerting"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        t.cmd("AT+CLCC").await[0],
        r#"+CLCC: 1,0,0,0,0,"10086",129"#,
        "answered"
    );
    m.remote_hangup();
    assert_eq!(t.lines_until(|_| true).await, ["NO CARRIER"]);

    m.set_auto_answer(Duration::ZERO);
    assert_eq!(t.cmd("ATD10010;").await, ["OK"]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        t.cmd("AT+CLCC").await[0],
        r#"+CLCC: 1,0,3,0,0,"10010",129"#,
        "never answered"
    );
    m.remote_busy();
    assert_eq!(t.lines_until(|_| true).await, ["BUSY"]);

    m.set_dial_result("NO CARRIER");
    assert_eq!(t.cmd("ATD112;").await, ["NO CARRIER"]);
    assert_eq!(t.cmd("AT+CLCC").await, ["OK"]);
    assert_eq!(t.cmd("ATD112;").await, ["OK"], "only the next ATD");
    assert_eq!(t.cmd("ATH").await, ["OK"]);
}

#[tokio::test]
async fn reboot_goes_quiet_then_says_rdy() {
    let m = Modem::new();
    m.set_reboot_quiet(Duration::from_millis(400));
    let mut t = term(&m).await;
    m.set_radio_off();
    assert_eq!(t.cmd("AT+QPCMV=1,2").await, ["OK"]);
    assert_eq!(t.cmd("AT+CFUN=1,1").await, ["OK"]);
    t.write(b"AT\r").await;
    assert!(
        t.silent(0.2).await,
        "no answer while restarting: {:?}",
        t.buf
    );
    assert_eq!(t.lines_until(|_| true).await, ["RDY"]);
    assert_eq!(m.boots(), 2);
    assert_eq!(t.cmd("AT").await, ["OK"]);
    assert_eq!(t.cmd("AT+CFUN?").await, ["+CFUN: 1", "OK"], "radio back on");
    assert_eq!(
        t.cmd("AT+QPCMV?").await,
        ["+QPCMV: 0", "OK"],
        "forgotten at restart"
    );
    assert!(
        m.received().contains(&"AT".to_string()),
        "logged while quiet too"
    );

    // With a hook, the hook decides.
    let (tx, mut rx) = mpsc::unbounded_channel();
    m.on_reboot(move || {
        let _ = tx.send(());
    });
    assert_eq!(t.cmd("AT+CFUN=15").await, ["OK"]);
    rx.recv().await.unwrap();
    assert_eq!(t.cmd("AT").await, ["OK"], "not quiet");
    assert_eq!(m.boots(), 2);
}

#[tokio::test]
async fn ims_settings_apply_at_boot() {
    let m = Modem::new_fresh();
    assert_eq!(m.boots(), 1);
    let mut t = term(&m).await;
    assert_eq!(
        t.cmd(r#"AT+QCFG="ims""#).await,
        [r#"+QCFG: "ims",0,0"#, "OK"]
    );
    assert_eq!(t.cmd("AT+CIREG?").await, ["+CIREG: 0,0", "OK"]);
    assert_eq!(t.cmd(r#"AT+QCFG="ims",1"#).await, ["OK"]);
    assert_eq!(
        t.cmd(r#"AT+QCFG="ims""#).await,
        [r#"+QCFG: "ims",1,0"#, "OK"],
        "registers at the next boot"
    );
    m.boot();
    assert_eq!(
        t.cmd(r#"AT+QCFG="ims""#).await,
        [r#"+QCFG: "ims",1,1"#, "OK"]
    );
    assert_eq!(t.cmd("AT+CIREG?").await, ["+CIREG: 0,1", "OK"]);
    assert_eq!(m.boots(), 2);
    m.set_sim(false);
    assert_eq!(m.boots(), 2, "the same start-up");
    assert_eq!(
        t.cmd(r#"AT+QCFG="ims""#).await,
        [r#"+QCFG: "ims",1,0"#, "OK"]
    );
    assert_eq!(
        t.cmd("AT+CGACT?").await,
        ["+CGACT: 1,0", "+CGACT: 2,0", "OK"]
    );

    let m = Modem::new();
    let mut t = term(&m).await;
    assert_eq!(
        t.cmd(r#"AT+QCFG="ims""#).await,
        [r#"+QCFG: "ims",1,1"#, "OK"]
    );
    assert_eq!(
        t.cmd(r#"AT+QCFG="usbnet""#).await,
        [r#"+QCFG: "usbnet",0"#, "OK"]
    );
    assert_eq!(
        t.cmd(r#"AT+QMAP="auto_connect""#).await,
        [r#"+QMAP: "auto_connect",0,0"#, "OK"]
    );
}

#[tokio::test]
async fn data_comes_up_with_auto_dial_and_the_right_apn() {
    let m = Modem::new();
    let mut t = term(&m).await;
    assert_eq!(
        t.cmd("AT+CGACT?").await,
        ["+CGACT: 1,0", "+CGACT: 2,1", "OK"],
        "QMI: nothing dials"
    );
    assert_eq!(t.cmd(r#"AT+QCFG="usbnet",1"#).await, ["OK"]);
    assert_eq!(t.cmd(r#"AT+QMAP="MPDN_rule",0,1,0,1,1"#).await, ["OK"]);
    let r = t.cmd(r#"AT+QMAP="mpdn_rule""#).await;
    assert_eq!(r[0], r#"+QMAP: "MPDN_rule",0,1,0,1,1"#);
    assert_eq!(r.len(), 5, "{r:?}");
    assert_eq!(
        t.cmd("AT+CGACT?").await[0],
        "+CGACT: 1,0",
        "usbnet applies at boot"
    );
    m.boot();
    assert_eq!(t.cmd("AT+CGACT?").await[0], "+CGACT: 1,1");
    let r = t.cmd("AT+CGCONTRDP").await;
    assert!(r[0].starts_with(r#"+CGCONTRDP: 1,5,"cmnet","#), "{r:?}");
    assert!(r[1].starts_with(r#"+CGCONTRDP: 2,6,"ims""#), "{r:?}");

    m.require_apn("CMIOT");
    assert_eq!(t.cmd("AT+CGACT?").await[0], "+CGACT: 1,0", "wrong APN");
    assert_eq!(t.cmd(r#"AT+CGDCONT=1,"IPV4V6","cmiot""#).await, ["OK"]);
    assert_eq!(
        t.cmd("AT+CGDCONT?").await,
        [
            r#"+CGDCONT: 1,"IPV4V6","cmiot","0.0.0.0",0,0"#,
            r#"+CGDCONT: 2,"IPV4V6","ims","0.0.0.0",0,0"#,
            "OK"
        ]
    );
    assert_eq!(t.cmd("AT+CGACT?").await[0], "+CGACT: 1,1");
    assert_eq!(t.cmd(r#"AT+CGDCONT=3,"IP","x""#).await, ["OK"]);
    assert_eq!(
        t.cmd("AT+CGDCONT?").await[2],
        r#"+CGDCONT: 3,"IP","x","0.0.0.0",0,0"#
    );
    assert_eq!(t.cmd("AT+CGDCONT=3").await, ["ERROR"]);

    assert_eq!(t.cmd("AT+CFUN=4").await, ["OK"]);
    assert_eq!(t.cmd("AT+CGACT?").await[0], "+CGACT: 1,0", "radio off");
    assert_eq!(t.cmd("AT+CFUN=1").await, ["OK"]);

    assert_eq!(t.cmd(r#"AT+CGAUTH=1,1,"u1","p1""#).await, ["OK"]);
    assert_eq!(m.auth(1), r#"1,"u1","p1""#);
    assert_eq!(t.cmd(r#"AT+QICSGP=2,1,"ims","u2","p2",2"#).await, ["OK"]);
    assert_eq!(m.auth(2), r#"2,"u2","p2""#);
    assert_eq!(
        t.cmd("AT+CGAUTH?").await,
        [r#"+CGAUTH: 1,1,"u1""#, r#"+CGAUTH: 2,2,"u2""#, "OK"]
    );
    assert_eq!(t.cmd("AT+CGAUTH=1").await, ["ERROR"]);
    assert_eq!(m.auth(3), "");
}

#[tokio::test]
async fn radio_off_and_settings() {
    let m = Modem::new();
    let mut t = term(&m).await;
    assert_eq!(t.cmd("AT+CFUN=0").await, ["OK"]);
    assert_eq!(t.cmd("AT+CFUN?").await, ["+CFUN: 0", "OK"]);
    assert_eq!(t.cmd("AT+CEREG?").await, ["+CEREG: 0,0", "OK"]);
    assert_eq!(t.cmd("AT+C5GREG?").await, ["+C5GREG: 0,0", "OK"]);
    assert_eq!(t.cmd("AT+COPS?").await, ["+COPS: 0", "OK"]);
    assert_eq!(t.cmd("AT+CSQ").await, ["+CSQ: 99,99", "OK"]);
    assert_eq!(t.cmd("AT+CFUN=1").await, ["OK"]);
    assert_eq!(t.cmd("AT+CSQ").await, ["+CSQ: 24,99", "OK"]);
    m.set_radio_off();
    assert_eq!(t.cmd("AT+CFUN?").await, ["+CFUN: 4", "OK"]);
    m.boot();
    assert_eq!(t.cmd("AT+CFUN?").await, ["+CFUN: 1", "OK"]);

    assert_eq!(t.cmd(r#"AT+QNWPREFCFG="mode_pref",LTE:NR5G"#).await, ["OK"]);
    assert_eq!(
        t.cmd(r#"AT+QNWPREFCFG="mode_pref""#).await,
        [r#"+QNWPREFCFG: "mode_pref",LTE:NR5G"#, "OK"]
    );
    assert_eq!(t.cmd(r#"AT+QMAP="auto_connect",0,1"#).await, ["OK"]);
    assert_eq!(
        t.cmd(r#"AT+QMAP="auto_connect""#).await,
        [r#"+QMAP: "auto_connect",0,1"#, "OK"]
    );
    assert_eq!(t.cmd(r#"AT+QMAP="MPDN_rule",7,1,0,1,1"#).await, ["OK"]);
    assert_eq!(
        t.cmd(r#"AT+QMAP="MPDN_rule""#).await[0],
        r#"+QMAP: "MPDN_rule",7,1,0,1,1"#,
        "new rules go first"
    );
    assert_eq!(t.cmd("AT+QUIMSLOT=2").await, ["OK"]);
    assert_eq!(t.cmd("AT+QUIMSLOT?").await, ["+QUIMSLOT: 2", "OK"]);
    assert_eq!(t.cmd("AT+QUIMSLOT=3").await, ["ERROR"]);
    assert_eq!(t.cmd("AT+QSIMDET=1,0").await, ["OK"]);
    assert_eq!(t.cmd("AT+QSIMDET?").await, ["+QSIMDET: 1,0", "OK"]);
    assert_eq!(
        t.cmd(r#"AT+QCFG="usbcfg""#).await,
        [r#"+QCFG: "usbcfg",0x2C7C,0x0800,1,1,1,1,1,1,0"#, "OK"]
    );
    assert_eq!(
        t.cmd(r#"AT+QCFG="usbcfg",0x2C7C,0x0800,1"#).await,
        ["ERROR"]
    );
    assert_eq!(
        t.cmd(r#"AT+QCFG="usbcfg",0x2c7c,0x0800,1,1,1,1,1,1,1"#)
            .await,
        ["OK"]
    );
    assert_eq!(
        m.usb_config(),
        "0x2c7c,0x0800,1,1,1,1,1,1,1",
        "original case"
    );
    assert_eq!(
        t.cmd(r#"AT+QCFG="usbcfg""#).await[0],
        r#"+QCFG: "usbcfg",0x2c7c,0x0800,1,1,1,1,1,1,1"#
    );
    assert_eq!(t.cmd("AT+QPCMV?").await, ["+QPCMV: 0", "OK"]);
    assert_eq!(t.cmd("AT+QPCMV=1,2").await, ["OK"]);
    assert_eq!(t.cmd("AT+QPCMV?").await, ["+QPCMV: 1,2", "OK"]);
}

#[tokio::test]
async fn urcs_go_to_the_latest_client_in_order() {
    let m = Modem::new();
    let mut a = term(&m).await;
    a.write(b"AT+TESTURCMID\r").await;
    assert_eq!(a.lines_until(is_final).await, ["+CSQ: 20,99", "RING", "OK"]);
    assert_eq!(a.cmd("AT+TESTURC").await, ["OK"]);
    assert_eq!(a.lines_until(|_| true).await, [r#"+CMTI: "ME",3"#]);

    let mut b = term(&m).await;
    m.inject("+QIND: test");
    assert_eq!(b.lines_until(|_| true).await, ["+QIND: test"]);
    assert!(a.silent(0.1).await);
    drop(b);
    tokio::time::sleep(Duration::from_millis(50)).await;
    m.inject("+QIND: nobody");
    assert!(a.silent(0.1).await, "the older client does not get it back");
    assert_eq!(a.cmd("AT").await, ["OK"], "but is still served");

    let started = std::time::Instant::now();
    assert_eq!(a.cmd("AT+TESTSLOW").await, ["OK"]);
    assert!(started.elapsed() >= Duration::from_millis(1400));
}

// ---------------------------------------------------------------- fake bus

#[tokio::test]
async fn bus_plug_open_unplug() {
    let bus = FakeBus::new();
    let m1 = with_imei("860000000000007");
    let m2 = Modem::new();
    assert_eq!(bus.plug(&m1), "001.004");
    assert_eq!(bus.plug(&m2), "001.005");
    bus.plug_device(FakeDevice {
        key: "001.002".into(),
        vid: 0x05C6,
        pid: 0x9008,
        name: "QDLoader".into(),
    });
    let keys: Vec<String> = bus.devices().into_iter().map(|d| d.key).collect();
    assert_eq!(keys, ["001.002", "001.004", "001.005"]);
    assert_eq!(
        bus.devices()[1],
        FakeDevice {
            key: "001.004".into(),
            vid: 0x2C7C,
            pid: 0x0801,
            name: "Fake RM520N".into()
        }
    );
    assert_eq!(bus.devices()[1].port(), "fake:001.004");

    let mut t = Term {
        s: bus.open("001.004").unwrap(),
        buf: String::new(),
    }
    .quiet()
    .await;
    assert_eq!(t.cmd("AT+CGSN").await, ["860000000000007", "OK"]);
    assert_eq!(
        bus.open("001.002").unwrap_err().kind(),
        io::ErrorKind::NotFound,
        "no modem behind it"
    );
    assert_eq!(
        bus.open("001.009").unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    bus.fail(
        "001.005",
        Some(io::Error::new(
            io::ErrorKind::ResourceBusy,
            "held by another program",
        )),
    );
    let e = bus.open("001.005").unwrap_err();
    assert_eq!(
        (e.kind(), e.to_string().as_str()),
        (io::ErrorKind::ResourceBusy, "held by another program")
    );
    bus.fail("001.005", None);
    bus.open("001.005").unwrap();

    assert!(bus.unplug("001.004").unwrap().same(&m1));
    assert!(bus.unplug("001.004").is_none());
    assert!(!t.fill(2.0).await, "the open connection ends");
    assert!(t.s.write_all(b"AT\r").await.is_err() || !t.fill(0.2).await);
}

#[tokio::test]
async fn bus_reboot_re_enumerates() {
    let bus = FakeBus::new();
    let m = Modem::new();
    m.set_usb_pid(1, 0x0901);
    let key = bus.plug(&m);
    bus.reboot_on_command(&m, Duration::from_millis(200));
    let mut t = Term {
        s: bus.open(&key).unwrap(),
        buf: String::new(),
    }
    .quiet()
    .await;
    assert_eq!(t.cmd(r#"AT+QCFG="usbnet",1"#).await, ["OK"]);
    assert_eq!(t.cmd("AT+CFUN=1,1").await, ["OK"]);
    assert!(!t.fill(2.0).await, "unplugged: the connection ends");
    assert!(bus.devices().is_empty());
    let deadline = Instant::now() + Duration::from_secs(3);
    while bus.devices().is_empty() {
        assert!(Instant::now() < deadline, "not back");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let d = &bus.devices()[0];
    assert_eq!(
        (d.key.as_str(), d.vid, d.pid),
        ("001.005", 0x2C7C, 0x0901),
        "new address, the PID of ECM"
    );
    assert_eq!(m.boots(), 2);
    let mut t = Term {
        s: bus.open("001.005").unwrap(),
        buf: String::new(),
    }
    .quiet()
    .await;
    assert_eq!(
        t.cmd(r#"AT+QCFG="usbnet""#).await,
        [r#"+QCFG: "usbnet",1"#, "OK"],
        "settings kept"
    );
    assert!(bus.modem("001.005").unwrap().same(&m));
}

#[test]
fn helpers() {
    assert_eq!(
        tpdu_len("0891683108100005F00405810180F600006221308111242302E834"),
        18
    );
    assert_eq!(tpdu_len("zz"), 0);
    assert_eq!(tpdu_len(""), 0);
    assert_eq!(
        setting_write(r#"AT+QCFG="USBNET",1"#),
        Some((r#"AT+QCFG="USBNET""#, "USBNET", "1"))
    );
    assert_eq!(setting_write(r#"AT+QCFG="USBNET""#), None);
    assert_eq!(setting_write(r#"AT+QCFG="USB NET",1"#), None);
    assert_eq!(setting_write(r#"AT+QCFG="USBNET","#), None);
    assert_eq!(setting_write(r#"AT+QENG="SERVINGCELL",1"#), None);
    assert_eq!(tail("ATDé", 4), "");
}
