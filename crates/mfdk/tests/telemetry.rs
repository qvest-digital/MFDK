//! `#[derive(mfdk::Telemetry)]`: a struct's words read back as the object
//! its schema describes, under the type the descriptor writes.

use mfdk::__private::mfdk_describe::telemetry::TelemetryType;
use mfdk::Telemetry;
use serde_json::json;

#[derive(Clone, Copy, mfdk::Telemetry)]
pub struct Bus {
    pub rms: [f32; 2],
    pub clips: i8,
    pub r#in: bool,
}

#[derive(Clone, Copy, mfdk::Telemetry)]
pub struct Desk {
    pub main: Bus,
    pub aux: u64,
}

// The fields are declared out of the order of their names, in which the
// descriptor's object holds them.
#[test]
fn a_struct_reads_back_from_its_words() {
    let desk = Desk {
        main: Bus {
            rms: [0.5, f32::NAN],
            clips: -3,
            r#in: true,
        },
        // A TAI time in ns, which a double cannot hold.
        aux: 1_766_102_437_123_456_789,
    };
    let declared = json!({"struct": {
        "aux": "u64",
        "main": {"struct": {"clips": "i8", "in": "bool", "rms": "f32[2]"}},
    }});
    assert_eq!(Desk::TYPE.declared(), declared);
    let ty = TelemetryType::parse(&declared).unwrap();
    assert_eq!(ty, Desk::TYPE, "what a host compares a publish with");
    let words: Vec<u64> = (0..ty.words()).map(|i| desk.word(i)).collect();
    // By field name, a negative integer sign-extended, a float its bits.
    let (half, nan) = (0.5f32.to_bits().into(), f32::NAN.to_bits().into());
    assert_eq!(words, [desk.aux, -3i64 as u64, 1, half, nan]);
    assert_eq!((Bus::WORDS, Desk::WORDS), (4, 5));
    let value = json!({
        "aux": "1766102437123456789",
        "main": {"clips": -3, "in": true, "rms": [0.5, null]},
    });
    assert_eq!(ty.json(&words), value);
    assert_eq!(desk.word(5), 0, "past the last");
    let schema = jsonschema::draft202012::new(&ty.schema()).unwrap();
    assert!(schema.is_valid(&value));
    for pointer in ["/aux", "/main/rms/1", "/main/in"] {
        let mut other = value.clone();
        *other.pointer_mut(pointer).unwrap() = json!("x");
        assert!(!schema.is_valid(&other), "{other}");
    }
    let mut number = value.clone();
    number["aux"] = json!(desk.aux);
    assert!(!schema.is_valid(&number), "{number}");
    assert!(!schema.is_valid(&json!({"aux": "1"})));
}
