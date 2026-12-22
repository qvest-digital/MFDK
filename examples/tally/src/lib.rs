//! Map cue events to tally changes on a soft-rt pull domain.
//!
//! Send `{"args":{"cue":7,"tally":3}}` to `POST /api/v1/commands/map_cue`.
//! From the apply point, a cue starting with byte 7 produces a change
//! starting with byte 3. The remaining bytes pass through unchanged.
//! Empty and unmapped cues produce no change. Each tick writes one
//! envelope, even without cues. More than 32 changes or a mapped event
//! longer than 96 bytes makes the whole tick invalid.

use mfdk::{
    ApplyCtx, Component, Describe, Domain, Envelope, EnvelopeWriter, Event, Exec, Fill, Identity,
    In, Mode, Out, Outcome, Profile, Rate, Rational, Read, Reject, Tick, Ui,
};

const TICK: Domain = Domain::new("tick");
const CUES: In<Event> = In::new("cues");
const TALLY: Out<Event> = Out::new("tally");
const CAPACITY: u16 = 32;
const MAX_BYTES: u16 = 96;

#[derive(mfdk::Parameters, Clone, PartialEq, Debug)]
pub struct Config {
    /// Grain rate shared by the cue and tally flows.
    #[mfdk(change = breaking, default = "50/1", rates = ["25/1","50/1"])]
    pub grain_rate: Rational,
}

#[derive(mfdk::Commands, Clone, PartialEq, Debug)]
pub enum Cmd {
    /// Set or replace the tally ID for one cue ID.
    #[mfdk(name = "map_cue", keys = ["/map"], affects = [TALLY])]
    MapCue { cue: u8, tally: u8 },
}

#[derive(mfdk::State, Clone, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct State {
    #[mfdk(max_len = 256)]
    pub map: Vec<Option<u8>>,
}

#[mfdk::function(name = "tally", compute_version = 1)]
#[derive(Default)]
pub struct Tally;

impl Component for Tally {
    type Config = Config;
    type Command = Cmd;
    type State = State;
    type Params = State;

    fn describe(d: &mut Describe) {
        d.profile(Profile::per_booking(Mode::Lockstep).witness())
            .replicas(3, 3..=7);
        // A page of links needs no script, style or image.
        d.ui(
            Ui::embedded(mfdk::include_ui!("web")),
            Some("default-src 'none'; frame-ancestors 'self'; base-uri 'none'"),
        );
        d.domain(TICK)
            .rate(Rate::param(Config::GRAIN_RATE))
            .execution(Exec::SoftRtPull)
            .compute_us(1_000)
            .ahead_ms(40);
        d.input(CUES).formats(["video/smpte291"]).fill(Fill::None);
        d.output(TALLY)
            .domain(TICK)
            .format("video/smpte291")
            .capacity(CAPACITY.into(), MAX_BYTES.into())
            .identity(Identity::L3);
    }

    fn reduce(s: &mut State, cmd: &Cmd, _: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        let Cmd::MapCue { cue, tally } = *cmd;
        s.map.resize(256, None);
        s.map[usize::from(cue)] = Some(tally);
        Ok(())
    }

    fn derive(s: &State, _: &Config) -> State {
        s.clone()
    }

    fn process(&mut self, t: &mut Tick<'_>, p: &State) -> Outcome {
        let (ins, mut outs) = t.split();
        changes(p, ins.events(CUES), outs.events(TALLY))
    }
}

fn changes(p: &State, cues: Read<Envelope<'_>>, mut out: EnvelopeWriter<'_>) -> Outcome {
    let Read::Ready(cues) = cues else {
        return Outcome::Write;
    };
    for event in cues.events() {
        let Some((&cue, payload)) = event.split_first() else {
            continue;
        };
        let Some(&Some(id)) = p.map.get(usize::from(cue)) else {
            continue;
        };
        let mut change = [0; MAX_BYTES as usize];
        let Some(bytes) = change.get_mut(..event.len()) else {
            return Outcome::Invalid;
        };
        bytes[0] = id;
        bytes[1..].copy_from_slice(payload);
        if out.push(bytes).is_err() {
            return Outcome::Invalid;
        }
    }
    Outcome::Write
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapped() -> State {
        let config = Config {
            grain_rate: Rational::new(50, 1),
        };
        let rates = [(TICK, mfdk_time::Rate::new(50, 1).unwrap())];
        let ctx = ApplyCtx::new(&config, 0, None, &rates, &mfdk_time::Harness);
        let mut state = State::default();
        for (cue, tally) in [(7, 3), (255, 0), (7, 9)] {
            Tally::reduce(&mut state, &Cmd::MapCue { cue, tally }, &ctx).unwrap();
        }
        Tally::derive(&state, &config)
    }

    fn tick(events: Option<&[&[u8]]>) -> (Outcome, Vec<Vec<u8>>) {
        let mut input = [0; 4096];
        let cues = match events {
            None => Read::Missing,
            Some(events) => {
                let mut writer = EnvelopeWriter::start(&mut input, 33, 97);
                for event in events {
                    writer.push(event).unwrap();
                }
                Read::Ready(Envelope::read(&input).unwrap())
            }
        };
        let mut output = [0; 4096];
        let result = changes(
            &mapped(),
            cues,
            EnvelopeWriter::start(&mut output, CAPACITY, MAX_BYTES),
        );
        (
            result,
            Envelope::read(&output)
                .unwrap()
                .events()
                .map(<[u8]>::to_vec)
                .collect(),
        )
    }

    #[test]
    fn remapping_one_cue_keeps_other_mappings_order_and_payloads() {
        assert_eq!(
            tick(Some(&[&[7, 1], &[], &[1], &[255], &[7, 2]])),
            (Outcome::Write, vec![vec![9, 1], vec![0], vec![9, 2]])
        );
    }

    #[test]
    fn missing_empty_and_unmapped_cues_write_empty_envelopes() {
        for events in [None, Some(&[][..]), Some(&[&[1][..]][..])] {
            assert_eq!(tick(events), (Outcome::Write, vec![]));
        }
    }

    #[test]
    fn a_full_envelope_fits_but_either_overflow_invalidates_the_tick() {
        assert_eq!(
            tick(Some(&[&[7; 96][..]; 32])),
            (Outcome::Write, vec![[&[9][..], &[7; 95]].concat(); 32])
        );
        assert_eq!(tick(Some(&[&[7][..]; 33])).0, Outcome::Invalid);
        assert_eq!(tick(Some(&[&[7; 97]])).0, Outcome::Invalid);
    }
}
