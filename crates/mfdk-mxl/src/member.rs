//! Member flow ids: the flow each engine slot of a replicated output
//! writes, merged by the cluster into the output flow the instance names.

use std::fmt;

use sha1::{Digest, Sha1};

/// The namespace of member flow ids, 8ff3673d-e110-4192-97ee-847aa91e0b3c.
pub const MEMBER_NAMESPACE: [u8; 16] = [
    0x8f, 0xf3, 0x67, 0x3d, 0xe1, 0x10, 0x41, 0x92, 0x97, 0xee, 0x84, 0x7a, 0xa9, 0x1e, 0x0b, 0x3c,
];

/// The member flow id slot `slot` writes for the output flow `output`: the
/// version 5 UUID (RFC 9562) over `output NUL "replica-" slot` in
/// [`MEMBER_NAMESPACE`]. `output` is hashed as the instance spells it, as
/// the library chart hashes it for the redundancy set.
///
/// ```
/// use mfdk_mxl::member_flow_id;
/// assert_eq!(
///     member_flow_id("3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b", 0),
///     "62f5ff9a-ea32-52b7-a860-675db9301c2d",
/// );
/// ```
pub fn member_flow_id(output: &str, slot: u32) -> String {
    let name = format!("{output}\0replica-{slot}");
    uuid_v5(MEMBER_NAMESPACE, name.as_bytes())
}

/// The version 5 UUID (RFC 9562) of `name` in `namespace`, in its
/// hyphenated lower-case form.
///
/// ```
/// // RFC 9562's example: www.example.com in the DNS namespace.
/// let dns = [
///     0x6b, 0xa7, 0xb8, 0x10, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4,
///     0x30, 0xc8,
/// ];
/// assert_eq!(
///     mfdk_mxl::member::uuid_v5(dns, b"www.example.com"),
///     "2ed6657d-e927-568b-95e1-2665a8aea6a2",
/// );
/// ```
pub fn uuid_v5(namespace: [u8; 16], name: &[u8]) -> String {
    let mut hash = Sha1::new();
    hash.update(namespace);
    hash.update(name);
    let mut b = [0u8; 16];
    b.copy_from_slice(&hash.finalize()[..16]);
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// An instance's list of member flow ids for an output that the runtime
/// refuses at start. The process exits 78.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberError {
    /// Fewer ids than the mode has engines.
    TooFew {
        output: String,
        listed: usize,
        engines: u32,
    },
    /// An id that is not the member flow id of its slot.
    Mismatch {
        output: String,
        slot: u32,
        listed: String,
        expected: String,
    },
}

impl MemberError {
    pub fn exit_code(&self) -> u8 {
        78
    }
}

impl fmt::Display for MemberError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MemberError::TooFew {
                output,
                listed,
                engines,
            } => write!(
                f,
                "output flow {output} lists {listed} member flow ids, the mode has {engines} engines"
            ),
            MemberError::Mismatch {
                output,
                slot,
                listed,
                expected,
            } => write!(
                f,
                "output flow {output} lists {listed} for slot {slot}, its member flow id is {expected}"
            ),
        }
    }
}

impl std::error::Error for MemberError {}

/// Checks the member flow ids an instance lists for `output`, in slot order,
/// against the ids the runtime computes. An empty list passes: the runtime
/// computes its own. Otherwise the list holds at least `engines` ids, and
/// each id, extras included, is the one of its slot. Extras are unused.
pub fn check_listed(output: &str, listed: &[String], engines: u32) -> Result<(), MemberError> {
    if listed.is_empty() {
        return Ok(());
    }
    if listed.len() < engines as usize {
        return Err(MemberError::TooFew {
            output: output.to_owned(),
            listed: listed.len(),
            engines,
        });
    }
    for (slot, listed) in (0..).zip(listed) {
        let expected = member_flow_id(output, slot);
        if !listed.eq_ignore_ascii_case(&expected) {
            return Err(MemberError::Mismatch {
                output: output.to_owned(),
                slot,
                listed: listed.clone(),
                expected,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUT: &str = "3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b";
    /// The members the library chart renders for OUTPUT, from its unit test
    /// chart/tests/unit/timecode/lockstep_test.yaml.
    const CHART: [&str; 3] = [
        "62f5ff9a-ea32-52b7-a860-675db9301c2d",
        "0c78667a-25d1-509b-8b2f-b2d096569238",
        "d0a05e12-23a0-5fce-a95c-38887ffee1fd",
    ];

    #[test]
    fn the_member_ids_are_the_charts() {
        for (slot, id) in (0..).zip(CHART) {
            assert_eq!(member_flow_id(OUTPUT, slot), id);
        }
    }

    #[test]
    fn the_namespace_is_the_published_uuid() {
        let hex: String = MEMBER_NAMESPACE
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(hex, "8ff3673de110419297ee847aa91e0b3c");
    }

    #[test]
    fn the_output_is_hashed_as_spelled() {
        assert_ne!(
            member_flow_id(&OUTPUT.to_uppercase(), 0),
            member_flow_id(OUTPUT, 0)
        );
    }

    #[test]
    fn a_listed_set_passes_when_it_holds_every_engine_and_follows_the_rule() {
        let ids: Vec<String> = CHART.iter().map(|s| s.to_string()).collect();
        assert_eq!(check_listed(OUTPUT, &[], 3), Ok(()));
        assert_eq!(check_listed(OUTPUT, &ids, 3), Ok(()));
        // Three ids serve a mode of two engines; the third is unused.
        assert_eq!(check_listed(OUTPUT, &ids, 2), Ok(()));
        let upper: Vec<String> = ids.iter().map(|s| s.to_uppercase()).collect();
        assert_eq!(check_listed(OUTPUT, &upper, 3), Ok(()));
    }

    #[test]
    fn fewer_ids_than_engines_are_refused_with_exit_78() {
        let ids: Vec<String> = CHART[..2].iter().map(|s| s.to_string()).collect();
        let e = check_listed(OUTPUT, &ids, 3).unwrap_err();
        assert_eq!(
            e,
            MemberError::TooFew {
                output: OUTPUT.into(),
                listed: 2,
                engines: 3
            }
        );
        assert_eq!(e.exit_code(), 78);
    }

    #[test]
    fn an_id_of_another_slot_is_refused_with_exit_78() {
        let ids: Vec<String> = [CHART[0], CHART[2], CHART[1]]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let e = check_listed(OUTPUT, &ids, 2).unwrap_err();
        assert!(matches!(&e, MemberError::Mismatch { slot: 1, .. }), "{e:?}");
        assert_eq!(e.exit_code(), 78);
        // An extra is checked too: it is the id of its slot in a larger mode.
        let ids: Vec<String> = [CHART[0], CHART[1], CHART[0]]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(check_listed(OUTPUT, &ids, 2).is_err());
    }
}
