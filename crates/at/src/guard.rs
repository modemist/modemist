//! Risky AT commands: ones that can make a module unreachable, drop service,
//! wear flash, or that Modemist never sends (IMEI writes).
//!
//! The list comes from vendor manuals and community reports; none of it has
//! been reproduced on hardware yet. Port of the Go `guard` package.

use std::sync::OnceLock;

use regex_lite::Regex;

/// How careful the caller must be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Level {
    /// Nothing known against this command.
    #[default]
    None,
    /// May disconnect, reboot or wear flash; confirm before sending.
    Warn,
    /// May leave the module unreachable from this computer.
    Danger,
    /// Never sent (e.g. changing the IMEI).
    Block,
}

impl Level {
    /// The name used in the API: `ok`, `warning`, `danger`, `blocked`.
    pub fn name(self) -> &'static str {
        match self {
            Level::None => "ok",
            Level::Warn => "warning",
            Level::Danger => "danger",
            Level::Block => "blocked",
        }
    }

    /// Parses a profile's `level:` (`warn`, `danger`, `block`, or empty).
    pub fn parse(s: &str) -> Option<Level> {
        match s {
            "" => Some(Level::None),
            "warn" => Some(Level::Warn),
            "danger" => Some(Level::Danger),
            "block" => Some(Level::Block),
            _ => None,
        }
    }
}

impl std::fmt::Display for Level {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Why a command was flagged.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Finding {
    pub level: Level,
    pub reason: String,
}

/// An extra check, e.g. from a module profile. The pattern is matched
/// against the command with spaces removed, upper-cased.
#[derive(Clone, Debug)]
pub struct Rule {
    pub pattern: Regex,
    pub level: Level,
    pub reason: String,
}

// Patterns match the command with spaces removed, upper-cased.
const RULES: &[(&str, Level, &str)] = &[
    // --- never sent ---
    (r#"^AT\+EGMR=1,7"#, Level::Block, r#"writes the IMEI (illegal in many countries)"#),
    (r#"^AT\+EGMR=1,10"#, Level::Block, r#"writes the IMEI of SIM slot 2 (illegal in many countries)"#),
    (r#"^AT\+GTSN="#, Level::Block, r#"Fibocom serial/IMEI write"#),
    (r#"^AT\+SPIMEI="#, Level::Block, r#"UNISOC IMEI write"#),
    (r#"^AT\+QSIMLOCK="#, Level::Block, r#"SIM lock configuration"#),
    // --- can leave the module unreachable ---
    (r#"^AT\+QCFG="USBCFG","#, Level::Danger, r#"changes the USB VID/PID and interface set; a wrong value means the computer can no longer see the module. Read the current value first and change one field only"#),
    (r#"^AT\+QCFG="USBMODE",.*HOST"#, Level::Danger, r#"switches the module's USB to host mode; the device port disappears and only USB_BOOT recovery helps (RM500U)"#),
    (r#"^AT\+GTUSBMODE=(20|24|28|31)$"#, Level::Danger, r#"this Fibocom USB mode has no dedicated AT port; you may not be able to switch back from the computer"#),
    (r#"^AT\+QCFG="DATA_INTERFACE",1"#, Level::Danger, r#"moves the data interface to PCIe; the USB network interface goes away after reboot"#),
    (r#"^AT\+QCFG="PCIE[/-]MODE","#, Level::Danger, r#"changes the PCIe mode; on RM500U, EP mode without a host driver can boot-loop"#),
    (r#"^AT\+SPENGMD=0,1,0"#, Level::Danger, r#"puts the AT port into continuous engineering output until reboot (UNISOC)"#),
    // --- may drop service, reboot, or wear flash ---
    (r#"^AT\+QCFG="USBNET",3"#, Level::Warn, r#"RNDIS; on RM500Q some users could not find a working AT port afterwards"#),
    (r#"^AT\+QCFG="USBNET","#, Level::Warn, r#"changes the USB network mode; takes effect after reboot and the computer will see a different network interface"#),
    (r#"^AT\+GTUSBMODE=\d+"#, Level::Warn, r#"changes the USB mode; takes effect after reboot. Check that the new mode still has an AT port"#),
    (r#"^AT\+QNWLOCK="#, Level::Warn, r#"cell lock; a wrong cell means no service (Quectel says it is for testing)"#),
    (r#"^AT\+QNWLOCKFREQ="#, Level::Warn, r#"frequency lock; a wrong value means no service"#),
    (r#"^AT\+GTCELLLOCK=1"#, Level::Warn, r#"cell / frequency lock; a wrong value means no service"#),
    (r#"^AT\+CCELLCFG=1|^AT\+C5GCELLCFG="#, Level::Warn, r#"cell lock; a wrong value means no service"#),
    (r#"^AT\+QNWCFG="(LTE|NR5G)_EARFCN_LOCK""#, Level::Warn, r#"frequency lock; locking an unsupported band can crash the module"#),
    (r#"^AT\+QMBNCFG="AUTOSEL",1"#, Level::Warn, r#"automatic MBN selection; the module may reboot by itself"#),
    (r#"^AT\+QMAP="IPPT_NAT","#, Level::Warn, r#"changing IP passthrough NAT drops all data calls"#),
    (r#"^AT\+QMAP="MPDN_RULE",0,"#, Level::Warn, r#"changing rule 0 may reboot the module if its VLAN changes"#),
    (r#"^AT\+QCFG="USBSPEED","#, Level::Warn, r#"changes the USB speed limit after reboot"#),
    (r#"^AT\+QFOTADL=|^AT\+QFIREHOSE"#, Level::Warn, r#"firmware update; do not unplug until it finishes"#),
    (r#"^AT\+QUIMSLOT="#, Level::Warn, r#"switches SIM slot; fine occasionally, but frequent switching wears flash"#),
    (r#"^AT\+QPOWD|^AT\+CPWROFF|^AT\+CPOF"#, Level::Warn, r#"powers the module off; it stays off until power is cycled"#),];

fn rules() -> &'static [(Regex, Level, &'static str)] {
    static R: OnceLock<Vec<(Regex, Level, &'static str)>> = OnceLock::new();
    R.get_or_init(|| RULES.iter().map(|(p, l, r)| (Regex::new(p).expect("guard pattern"), *l, *r)).collect())
}

fn normalize(cmd: &str) -> String {
    cmd.split_whitespace().collect::<String>().to_uppercase()
}

/// The most severe finding for `cmd` (Level::None if nothing is known).
pub fn check(cmd: &str) -> Finding {
    check_with(cmd, &[])
}

/// `check` plus extra rules; the most severe finding wins. Extra rules can
/// add risks but never lower the built-in ones.
pub fn check_with(cmd: &str, extra: &[Rule]) -> Finding {
    let c = normalize(cmd);
    let mut best = Finding::default();
    for (re, level, reason) in rules() {
        if *level > best.level && re.is_match(&c) {
            best = Finding { level: *level, reason: reason.to_string() };
        }
    }
    for r in extra {
        if r.level > best.level && r.pattern.is_match(&c) {
            best = Finding { level: r.level, reason: r.reason.clone() };
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels() {
        assert_eq!(check("AT+CSQ").level, Level::None);
        assert_eq!(check(r#"AT+EGMR=1,7,"861234567890123""#).level, Level::Block);
        assert_eq!(check(r#"at+qcfg="usbnet", 1"#).level, Level::Warn);
        assert_eq!(check(r#"AT+QCFG="usbcfg",0x2C7C,0x0801"#).level, Level::Danger);
        assert_eq!(check("AT+GTUSBMODE=20").level, Level::Danger);
        assert_eq!(check("AT+GTUSBMODE=33").level, Level::Warn);
    }

    #[test]
    fn extra_rules_only_raise() {
        let extra = [Rule { pattern: Regex::new(r"^AT\+QTEST").unwrap(), level: Level::Warn, reason: "x".into() }];
        assert_eq!(check_with("AT+QTEST=1", &extra).level, Level::Warn);
        let low = [Rule { pattern: Regex::new(r"^AT\+EGMR").unwrap(), level: Level::Warn, reason: "x".into() }];
        assert_eq!(check_with(r#"AT+EGMR=1,7,"1""#, &low).level, Level::Block);
    }
}
