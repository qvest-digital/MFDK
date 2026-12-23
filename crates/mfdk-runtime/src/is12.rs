//! The IS-12 device model's link to the replica's command log and to the
//! monitors of its ports.

use std::sync::Arc;

use mfdk_nmos::device::{Device, Id, MAX_CHARACTERS, Values, Write};
use mfdk_replica::entry::Is12;
use mfdk_replica::observe::VALUE_BYTES;

use crate::monitor::Monitors;

// What the model lets a string hold always fits the log: a character
// takes at most the 6 bytes of a `\u` escape in JSON, and two quotes.
const _: () = assert!(6 * MAX_CHARACTERS + 2 <= VALUE_BYTES);

/// The IS-12 model's link to its replica: the values the log holds and
/// the writes it takes there, with the command API served, and what the
/// monitors judge. The log names an object by its role path, the model by
/// its oid.
pub struct Link {
    pub device: Arc<Device>,
    pub commands: crate::replica::Live,
    pub submit: Option<crate::replica::api::Is12Submit>,
    pub monitors: Arc<Monitors>,
}

impl Link {
    fn path(&self, oid: u32) -> Vec<String> {
        self.device.path(oid).unwrap_or_default().to_vec()
    }

    /// What a record names object `oid` by: its role path, or the oid no
    /// object has.
    fn object(&self, oid: u32) -> serde_json::Value {
        match self.device.path(oid) {
            Some(path) => path.into(),
            None => oid.into(),
        }
    }
}

impl mfdk_nmos::device::Link for Link {
    /// A value of an object this build does not declare is left out.
    fn values(&self) -> Values {
        let commands = self.commands.get();
        let judged = self.monitors.values(&self.device, commands.observed());
        let held = commands.observed().properties.clone();
        drop(commands);
        let parsed = held.into_iter().map(|((path, level, index), v)| {
            let oid = self.device.oid(&path)?;
            Some(((oid, level, index), serde_json::from_str(&v).ok()?))
        });
        parsed.flatten().chain(judged).collect()
    }

    fn counters(&self, oid: u32, method: u16) -> Vec<serde_json::Value> {
        let commands = self.commands.get();
        (self.monitors).counters(&self.path(oid), method, commands.observed())
    }

    fn submit(&self, w: Write) -> Result<(), String> {
        let Some(submit) = &self.submit else {
            let (Write::Set { oid, .. } | Write::Reset { oid }) = w;
            let property = match w {
                Write::Set { id, .. } => Some(id),
                Write::Reset { .. } => None,
            };
            crate::replica::api::is12_refused(self.object(oid), property, 500, "not_served");
            return Err("the command API is not served".into());
        };
        submit(match w {
            Write::Set { oid, id, value } => Is12::Set {
                path: self.path(oid),
                property: id,
                value: value.to_string(),
            },
            Write::Reset { oid } => Is12::Reset {
                path: self.path(oid),
            },
        })
    }

    fn refused(&self, oid: u32, property: Option<Id>, status: u16) {
        crate::replica::api::is12_refused(self.object(oid), property, status, "invalid");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;

    // The model reads the values the log holds and writes through the
    // command path: a value comes back as the JSON it was written as, on
    // the object of its role path whatever oid this release gives it, a
    // Set leaves as the write of that JSON's text, and without the
    // command API a write is refused.
    #[test]
    fn the_model_reads_and_writes_through_the_log() {
        use mfdk_nmos::device::{Link as _, Write};
        use mfdk_replica::entry::*;
        use mfdk_replica::state::State;
        use openraft::{CommittedLeaderId, LogId};
        let digests = [(IS12.to_owned(), is12_digest())];
        let mut c =
            mfdk_replica::timeline::Commands::new(digests.clone().into(), [0; 32], Decls::new());
        let path = |role: &str| vec!["root".into(), "receiver-monitors".into(), role.into()];
        let set = Is12::Set {
            path: path("cam-b"),
            property: (1, 6),
            value: r#""cam 1""#.into(),
        };
        let request = Request {
            key: None,
            principal: Principal::default(),
            name: IS12.into(),
            digest: is12_digest(),
            args: postcard::to_stdvec(&set).unwrap(),
            requested: Requested::Immediate,
            late: Late::Earliest,
            expires: None,
            preempt: false,
        };
        let receipt = Receipt { replica: 1, tai: 1 };
        let envelope = Envelope::receive(request, CommandId([1; 16]), receipt).unwrap();
        let stamp = Stamp {
            apply_at: 2,
            floor: 1,
            lead: 0,
            late_by: 0,
            term: 1,
        };
        let bodies = [
            Body::EnableCommands(digests.to_vec()),
            Body::Commands(vec![(envelope, stamp)]),
        ];
        for (index, body) in (1..).zip(bodies) {
            let entry = Entry {
                e_ns: 1,
                floor_ns: 1,
                body,
            };
            let at = LogId::new(CommittedLeaderId::new(1, 1), index);
            c.apply(at, Some(&entry.encode().unwrap())).unwrap();
        }
        let sent = Arc::new(Mutex::new(Vec::new()));
        let into = sent.clone();
        let submit: crate::replica::api::Is12Submit = Arc::new(move |w| {
            into.lock().unwrap().push(w);
            Ok(())
        });
        // The next release declares an input before `cam-b`.
        let device = |ports: &[&str]| {
            let ids = mfdk_nmos::Ids {
                seed: "s".into(),
                namespace: "n".into(),
                instance: "i".into(),
            };
            let ports: Vec<String> = ports.iter().map(|p| p.to_string()).collect();
            Arc::new(Device::new(&ids, "i n", ("f", "1"), (&ports, &[]), &[]))
        };
        let mut link = Link {
            device: device(&["cam-b"]),
            commands: crate::replica::Live::new(c),
            submit: Some(submit),
            monitors: Arc::default(),
        };
        assert_eq!(link.values(), [((5, 1, 6), json!("cam 1"))].into());
        link.device = device(&["cam-a"]);
        assert_eq!(link.values(), [].into());
        link.device = device(&["cam-a", "cam-b"]);
        assert_eq!(link.values(), [((6, 1, 6), json!("cam 1"))].into());
        let write = || Write::Set {
            oid: 6,
            id: (1, 6),
            value: json!(null),
        };
        link.submit(write()).unwrap();
        link.submit(Write::Reset { oid: 5 }).unwrap();
        let null = Is12::Set {
            path: path("cam-b"),
            property: (1, 6),
            value: "null".into(),
        };
        let reset = Is12::Reset {
            path: path("cam-a"),
        };
        assert_eq!(*sent.lock().unwrap(), [null, reset]);
        let alone = Link {
            submit: None,
            ..link
        };
        assert!(alone.submit(write()).is_err());
    }

    // A refused change leaves an event that names the object by its role
    // path, or by the oid no object has, and what was answered; so does
    // one the command API is not there to take. However many come, few
    // records are written and none is an audit record. Run in a process
    // of its own, whose standard output holds the records.
    #[test]
    fn refused_changes_leave_few_records_and_no_audit() {
        use mfdk_nmos::device::{Link as _, Write};
        const CHILD: &str = "MFDK_IS12_REFUSED_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let ids = mfdk_nmos::Ids {
                seed: "s".into(),
                namespace: "n".into(),
                instance: "i".into(),
            };
            let device = Device::new(&ids, "i n", ("f", "1"), (&[], &[]), &[]);
            let c = mfdk_replica::timeline::Commands::new([].into(), [0; 32], [].into());
            let link = Link {
                device: Arc::new(device),
                commands: crate::replica::Live::new(c),
                submit: None,
                monitors: Arc::default(),
            };
            link.refused(4, Some((1, 5)), 405);
            link.refused(99, None, 404);
            link.submit(Write::Reset { oid: 1 }).unwrap_err();
            (0..1000).for_each(|_| link.refused(4, Some((1, 5)), 405));
            return;
        }
        let name = "is12::tests::refused_changes_leave_few_records_and_no_audit";
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let out = String::from_utf8(out.stdout).unwrap();
        let records = out.lines().filter_map(|l| l.find('{').map(|at| &l[at..]));
        let records = records.filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok());
        let records: Vec<_> = records.collect();
        assert!((4..100).contains(&records.len()), "{out}");
        for r in &records {
            assert_eq!(
                (&r["kind"], &r["event"]),
                (&json!("event"), &json!("nmos.write_refused"))
            );
        }
        let first = records.iter().take(3);
        let first: Vec<_> = first
            .map(|r| json!([r["object"], r["property"], r["status"], r["count"]]))
            .collect();
        assert_eq!(
            first,
            [
                json!([["root", "receiver-monitors"], "1p5", 405, 1]),
                json!([99, null, 404, 1]),
                json!([["root"], null, 500, 1]),
            ],
            "{out}"
        );
    }
}
