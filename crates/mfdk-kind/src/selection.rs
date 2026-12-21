//! Descriptor rules shared by the runner and the CLI report reader.
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Singleton,
    Lockstep,
    TwoPlusWitness,
}

impl Mode {
    /// The modes a descriptor's first component offers.
    pub fn offered(descriptor: &Value) -> Vec<Mode> {
        let p = &descriptor["components"][0]["profile"];
        let has = |m: &str| {
            p["values"]
                .as_array()
                .is_some_and(|v| v.iter().any(|x| x == m))
        };
        let mut modes = Vec::new();
        if has("singleton") {
            modes.push(Mode::Singleton);
        }
        if has("lockstep") {
            modes.push(Mode::Lockstep);
        }
        if p["witness"] == true {
            modes.push(Mode::TwoPlusWitness);
        }
        modes
    }
}
pub const NMS_001: &str = "MFDK-NMS-001";
pub const NMS_002: &str = "MFDK-NMS-002";
pub const KND_001: &str = "MFDK-KND-001";
pub const RED_009: &str = "MFDK-RED-009";
pub const RED_001: &str = "MFDK-RED-001";
pub const RED_002: &str = "MFDK-RED-002";
pub const RED_007: &str = "MFDK-RED-007";
pub const CFG_003: &str = "MFDK-CFG-003";
pub const CFG_004: &str = "MFDK-CFG-004";
pub const CFG_005: &str = "MFDK-CFG-005";

/// Select only cases the function can exercise. Explicit kit cases
/// still fail when their fixture lacks a required capability.
/// MFDK-RED-002 checks the chart, the roll gate and the engines' Role,
/// which no function changes, so it runs only when listed.
pub fn eligible(descriptor: &Value, id: &str) -> bool {
    let modes = Mode::offered(descriptor);
    let replicated = modes.iter().any(|mode| *mode != Mode::Singleton);
    match id {
        KND_001 | RED_009 | CFG_004 => true,
        RED_001 => replicated,
        NMS_001 => replicated && descriptor["nmos"]["is04"] == true,
        NMS_002 => replicated && connects(descriptor),
        RED_007 => modes.contains(&Mode::TwoPlusWitness),
        CFG_003 => replicated && breaking_change(descriptor).is_some(),
        CFG_005 => writes_ahead(descriptor),
        _ => false,
    }
}

/// Whether the function of `descriptor` serves the Connection API for a
/// sender.
pub fn connects(descriptor: &Value) -> bool {
    let nmos = &descriptor["nmos"];
    let outputs = descriptor["components"][0]["outputs"].as_array();
    nmos["is04"] == true
        && nmos["is05"] == true
        && outputs.is_some_and(|o| o.iter().any(|o| o["nmos"] == "sender"))
}

/// Whether MFDK-CFG-005 installs the function of `descriptor`: it offers
/// a singleton, and a domain of its component declares a write-ahead of
/// at least 20 ms.
pub fn writes_ahead(descriptor: &Value) -> bool {
    let component = &descriptor["components"][0];
    let mut domains = component["domains"].as_object().into_iter().flatten();
    domains.any(|(_, d)| d["ahead"]["maxMs"].as_u64() >= Some(20))
        && Mode::offered(descriptor).contains(&Mode::Singleton)
}

/// A `breaking` parameter of the first component and a value other than
/// its default: a rational one's first other allowed rate, else a
/// boolean one's other value.
pub fn breaking_change(descriptor: &Value) -> Option<(String, Value)> {
    let params = descriptor["parameters"].as_object()?;
    let breaking = || params.iter().filter(|(_, p)| p["change"] == "breaking");
    let rational = breaking().find_map(|(name, p)| {
        let rates = p["rational"]["rates"].as_array()?;
        let other = rates.iter().find(|r| **r != p["default"])?;
        Some((name.clone(), other.clone()))
    });
    rational.or_else(|| {
        breaking().find_map(|(name, p)| {
            let flag = p.get("bool").and(p["default"].as_bool())?;
            Some((name.clone(), json!(!flag)))
        })
    })
}

pub const CASES: [&str; 10] = [
    KND_001, RED_009, CFG_004, RED_001, RED_007, CFG_003, CFG_005, NMS_001, NMS_002, RED_002,
];
