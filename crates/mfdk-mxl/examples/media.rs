//! Input source and independent output reader for chart/tests/media.sh.
use mfdk_mxl::{
    domain::Domain,
    flow::{Essence, FlowDef, Format, Scan},
    member_flow_id,
};
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::Libmxl;
use std::{
    env, io,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

const INPUT: &str = "8f7e9be3-e818-4a43-92ff-e945410ed730";
const OUTPUT: &str = "6fe114bb-07db-471b-a3bf-f39c06c11ed8";
const BLOCK: u64 = 960;

// Nonzero and exactly representable, including after multiplication by ten.
fn sample(i: u64) -> f32 {
    ((i % 1_000_003) + 1) as f32 / 16_777_216.0
}

fn main() {
    let args: Vec<_> = env::args().collect();
    let video = match args[1].as_str() {
        "v210" => true,
        "gain" => false,
        other => panic!("unknown example {other}"),
    };
    let (n, d) = args[2].split_once('/').unwrap();
    let rate = Rate::new(n.parse().unwrap(), d.parse().unwrap()).unwrap();
    // SAFETY: the runtime image supplies libmxl with no caller prerequisites.
    let lib = unsafe { Libmxl::new("/opt/mxl/lib/libmxl.so.1") }.unwrap();
    let clock = Mxl::new(&lib);
    let domain = Domain::open(&lib, Path::new("/run/mxl")).unwrap();
    let step = if video { 1 } else { BLOCK };
    if args.len() == 3 {
        source(&domain, &clock, rate, step, video);
    }
    let (id, format) = if video {
        (
            member_flow_id(OUTPUT, args[3].parse().unwrap()),
            Format::Video,
        )
    } else {
        (OUTPUT.into(), Format::Audio)
    };
    let reader = domain.reader(&id, format, rate).unwrap();
    if video {
        // Wait for all three exec sessions before sampling a moving flow.
        println!("ready");
        for request in io::stdin().lines() {
            assert_eq!(request.unwrap(), "read");
            let start = reader.head().unwrap().checked_add(1).unwrap();
            check(&reader, &id, start, step, 12);
            println!("{start} {}", start + 12);
        }
    } else {
        // The command can be applied before output catches up to its apply point.
        let (seconds, nanos) = args[3].split_once(':').unwrap();
        let at = seconds.parse::<u64>().unwrap() * 1_000_000_000 + nanos.parse::<u64>().unwrap();
        let first = clock.first_index_from(rate, at);
        let start = reader.head().unwrap().max(first).div_ceil(step) * step;
        check(&reader, &id, start, step, 6);
        println!("{id} samples {start}..{} OK", start + 6 * step);
    }
}

fn check(reader: &mfdk_mxl::read::Reader<'_, '_>, id: &str, start: u64, step: u64, count: usize) {
    let video = step == 1;
    let deadline = Instant::now() + Duration::from_secs(15);
    for i in (start..).step_by(step as usize).take(count) {
        let end = i + step;
        while reader.head().unwrap() < if video { i } else { end } {
            assert!(Instant::now() < deadline, "{id} stalled before {i}");
            thread::sleep(Duration::from_millis(2));
        }
        if video {
            let g = reader.grain(i).unwrap();
            assert_eq!(g.index, i);
            assert_eq!(g.payload.len(), 4 * 128); // Four rows of 48 v210 pixels.
            assert!(
                g.payload
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .all(|x| *x == i.to_le_bytes()),
                "wrong picture at {i}"
            );
        } else {
            let b = reader.samples(i..end).unwrap();
            assert_eq!(b.channels(), 1);
            let mut j = i;
            for x in b.channel(0).into_iter().flat_map(|p| p.as_chunks::<4>().0) {
                // +20 dB multiplies amplitude by ten.
                assert_eq!(*x, (sample(j) * 10.0).to_le_bytes(), "wrong sample at {j}");
                j += 1;
            }
            assert_eq!(j, end);
        }
    }
}

fn source(domain: &Domain<'_>, clock: &Mxl<'_>, rate: Rate, step: u64, video: bool) -> ! {
    let def = FlowDef {
        id: INPUT.into(),
        label: "source".into(),
        group_hint: "media:source".into(),
        lateness: Some((10_000_000, 0)),
        its_shift: vec![],
        ordered_merge: false,
        rate,
        essence: if video {
            Essence::Video {
                media_type: "video/v210".into(),
                width: 48,
                height: 4,
                scan: Scan::Progressive,
                colorspace: "BT709".into(),
                transfer: "SDR".into(),
            }
        } else {
            Essence::Audio { channels: 1 }
        },
    };
    let mut grains = video.then(|| domain.grain_writer(&def).unwrap());
    let mut samples = (!video).then(|| domain.sample_writer(&def).unwrap());
    let mut engine = Command::new("/engine").spawn().unwrap();
    let mut i = clock.index_at(rate, clock.now()) / step * step;
    loop {
        clock.sleep_until(clock.time_of(rate, i + step));
        if let Some(status) = engine.try_wait().unwrap() {
            panic!("engine exited: {status}");
        }
        if let Some(w) = &mut grains {
            let mut g = w.open(i).unwrap();
            for chunk in g.payload().as_chunks_mut::<8>().0 {
                chunk.copy_from_slice(&i.to_le_bytes());
            }
            g.commit().unwrap();
        }
        if let Some(w) = &mut samples {
            let mut b = w.open(i..i + step).unwrap();
            for (j, x) in (i..).zip(
                b.channel(0)
                    .into_iter()
                    .flat_map(|p| p.as_chunks_mut::<4>().0),
            ) {
                x.copy_from_slice(&sample(j).to_le_bytes());
            }
            b.commit().unwrap();
        }
        i += step;
    }
}
