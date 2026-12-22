//! The class and datatype descriptors of the IS-12 device model, as AMWA
//! publishes them: MS-05-02 v1.0.0 (`models/` of AMWA-TV/ms-05-02) and the
//! BCP-008 monitors (`monitoring/models/` of
//! AMWA-TV/nmos-control-feature-sets f44bc5a), both Apache-2.0, kept
//! verbatim under `models/` with their LICENSE and NOTICE.

use std::sync::LazyLock;

use serde_json::{Value, json};

macro_rules! embed {
    ($dir:literal: $($name:literal)*) => {
        &[$(include_str!(concat!("../models/", $dir, "/", $name, ".json"))),*]
    };
}

const CLASSES: &[&str] = embed!("classes":
    "1" "1.1" "1.2" "1.2.2" "1.2.2.1" "1.2.2.2" "1.3" "1.3.1" "1.3.2");

const DATATYPES: &[&str] = embed!("datatypes":
    "NcBlockMemberDescriptor" "NcClassDescriptor" "NcClassId" "NcConnectionStatus" "NcCounter"
    "NcDatatypeDescriptor" "NcDatatypeDescriptorEnum" "NcDatatypeDescriptorPrimitive"
    "NcDatatypeDescriptorStruct" "NcDatatypeDescriptorTypeDef" "NcDatatypeType" "NcDescriptor"
    "NcDeviceGenericState" "NcDeviceOperationalState" "NcElementId" "NcEnumItemDescriptor"
    "NcEssenceStatus" "NcEventDescriptor" "NcEventId" "NcFieldDescriptor" "NcId" "NcLinkStatus"
    "NcManufacturer" "NcMethodDescriptor" "NcMethodId" "NcMethodResult"
    "NcMethodResultBlockMemberDescriptors" "NcMethodResultClassDescriptor"
    "NcMethodResultCounters" "NcMethodResultDatatypeDescriptor" "NcMethodResultError"
    "NcMethodResultId" "NcMethodResultLength" "NcMethodResultPropertyValue" "NcMethodStatus"
    "NcName" "NcOid" "NcOrganizationId" "NcOverallStatus" "NcParameterConstraints"
    "NcParameterConstraintsNumber" "NcParameterConstraintsString" "NcParameterDescriptor"
    "NcProduct" "NcPropertyChangeType" "NcPropertyChangedEventData" "NcPropertyConstraints"
    "NcPropertyConstraintsNumber" "NcPropertyConstraintsString" "NcPropertyDescriptor"
    "NcPropertyId" "NcRegex" "NcResetCause" "NcRolePath" "NcStreamStatus"
    "NcSynchronizationStatus" "NcTimeInterval" "NcTouchpoint" "NcTouchpointNmos"
    "NcTouchpointNmosChannelMapping" "NcTouchpointResource" "NcTouchpointResourceNmos"
    "NcTouchpointResourceNmosChannelMapping" "NcTransmissionStatus" "NcUri" "NcUuid"
    "NcVersionCode");

/// The datatypes MS-05-02 defines in prose rather than as models.
const PRIMITIVES: &[&str] = &[
    "NcBoolean",
    "NcInt16",
    "NcInt32",
    "NcInt64",
    "NcUint16",
    "NcUint32",
    "NcUint64",
    "NcFloat32",
    "NcFloat64",
    "NcString",
];

fn parse(texts: &[&str]) -> Vec<Value> {
    let parsed = texts
        .iter()
        .map(|t| serde_json::from_str(t).expect("a model is JSON"));
    parsed.collect()
}

static CLASS_LIST: LazyLock<Vec<Value>> = LazyLock::new(|| parse(CLASSES));
static DATATYPE_LIST: LazyLock<Vec<Value>> = LazyLock::new(|| {
    let mut all = parse(DATATYPES);
    all.extend(PRIMITIVES.iter().map(|name| {
        json!({"name": name, "type": 0, "constraints": null, "description": "Primitive datatype"})
    }));
    all
});

/// Every class descriptor, each with its own members only.
pub fn classes() -> &'static [Value] {
    &CLASS_LIST
}

/// Every datatype descriptor, the primitives included.
pub fn datatypes() -> &'static [Value] {
    &DATATYPE_LIST
}

/// The descriptor of the class `id`.
pub fn class(id: &[u32]) -> Option<&'static Value> {
    classes().iter().find(|c| c["classId"] == json!(id))
}

/// The classes `id` derives from, the root first, itself last: the
/// prefixes of its id that name a class.
fn lineage(id: &[u32]) -> impl Iterator<Item = &'static Value> + '_ {
    (1..=id.len()).filter_map(|n| class(&id[..n]))
}

/// The descriptor of the class `id` with the properties, methods and
/// events of every class it derives from, the root's first.
pub fn class_inherited(id: &[u32]) -> Option<Value> {
    let mut out = class(id)?.clone();
    for key in ["properties", "methods", "events"] {
        let all = lineage(id).flat_map(|c| c[key].as_array().into_iter().flatten().cloned());
        out[key] = Value::Array(all.collect());
    }
    Some(out)
}

/// The descriptor of the datatype `name`; with `inherited`, a struct
/// with the fields of every struct it derives from, the root's first.
pub fn datatype(name: &str, inherited: bool) -> Option<Value> {
    let find = |n: &str| datatypes().iter().find(|d| d["name"] == n);
    let mut out = find(name)?.clone();
    if inherited && out["fields"].is_array() {
        let mut chain = vec![find(name)?];
        while let Some(parent) = chain[0]["parentType"].as_str().and_then(find) {
            chain.insert(0, parent);
        }
        let fields = chain
            .iter()
            .flat_map(|d| d["fields"].as_array().into_iter().flatten());
        out["fields"] = Value::Array(fields.cloned().collect());
    }
    Some(out)
}

/// The descriptor of member `id`, `(level, index)`, among `kind`
/// (`properties` or `methods`) of the class `class` or a class it derives
/// from.
pub fn member(class: &[u32], kind: &str, (level, index): (u16, u16)) -> Option<&'static Value> {
    let own = lineage(class).flat_map(move |c| c[kind].as_array().into_iter().flatten());
    own.into_iter()
        .find(|m| m["id"] == json!({"level": level, "index": index}))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every embedded descriptor parses and names itself, so the class
    // manager serves each one and finds it by its key.
    #[test]
    fn every_model_is_served_by_its_key() {
        assert_eq!(classes().len(), CLASSES.len());
        for c in classes() {
            let id: Vec<u32> = serde_json::from_value(c["classId"].clone()).unwrap();
            assert_eq!(class(&id), Some(c));
        }
        for d in datatypes() {
            let name = d["name"].as_str().unwrap();
            assert_eq!(datatype(name, false).as_ref(), Some(d));
        }
        assert_eq!(datatypes().len(), DATATYPES.len() + PRIMITIVES.len());
    }

    // A receiver monitor has the members of the worker and status monitor
    // classes it derives from, and inherits NcObject's Get.
    #[test]
    fn a_class_carries_what_it_derives() {
        let monitor = class_inherited(&[1, 2, 2, 1]).unwrap();
        let names: Vec<&str> = (monitor["properties"].as_array().unwrap().iter())
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(names[..2], ["classId", "oid"]);
        assert!(names.contains(&"enabled") && names.contains(&"statusReportingDelay"));
        assert_eq!(names.last(), Some(&"autoResetCountersAndMessages"));
        assert_eq!(
            member(&[1, 2, 2, 1], "methods", (1, 1)).unwrap()["name"],
            "Get"
        );
        assert!(member(&[1, 1], "methods", (4, 3)).is_none());
        let fields = datatype("NcBlockMemberDescriptor", true).unwrap()["fields"].clone();
        assert_eq!(fields[0]["name"], "description");
        assert_eq!(fields.as_array().unwrap().len(), 7);
        assert_eq!(datatype("NcBoolean", true).unwrap()["type"], 0);
    }
}
