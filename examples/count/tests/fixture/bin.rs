//! The tick counter, whose first `process` on a join's replay thread
//! panics: a fault the engines that run the tick live do not share. Its
//! state takes five ticks to construct there, after the donor's copy is
//! taken, so that a join has ticks to replay. Once `MISS` names a file
//! that exists, it removes the file and leaves the tick out of its count,
//! as a count of the reads its input gave lacks one that came late. With
//! `--lock <path>` it writes its lock there and prints its descriptor
//! digest, for the test that spawns it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mfdk::__private::mfdk_describe::{descriptor, jcs};
use mfdk::{ApplyCtx, Component, Describe, Outcome, Reject, Tick};
use mfdk_example_count::{Cmd, Config, Count, State};

#[mfdk::function(name = "count-replay-fault", compute_version = 1)]
#[derive(mfdk::Snapshot)]
struct Faulty {
    ticks: u64,
}

/// Whether this thread runs a join's replay.
fn replays() -> bool {
    std::thread::current().name() == Some("replay")
}

impl Default for Faulty {
    fn default() -> Faulty {
        if replays() {
            std::thread::sleep(Duration::from_millis(100));
        }
        Faulty { ticks: 0 }
    }
}

impl Component for Faulty {
    type Config = Config;
    type Command = Cmd;
    type State = State;
    type Params = State;

    fn describe(d: &mut Describe) {
        Count::describe(d);
    }

    fn reduce(s: &mut State, cmd: &Cmd, ctx: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        Count::reduce(s, cmd, ctx)
    }

    fn derive(s: &State, config: &Config) -> State {
        Count::derive(s, config)
    }

    fn process(&mut self, t: &mut Tick<'_>, p: &State) -> Outcome {
        static FAULTED: AtomicBool = AtomicBool::new(false);
        assert!(
            !replays() || FAULTED.swap(true, Ordering::Relaxed),
            "a fault"
        );
        let missed = std::env::var_os("MISS").filter(|_| !replays());
        if missed.is_some_and(|file| std::fs::remove_file(file).is_ok()) {
            self.ticks -= 1;
        }
        let mut count = Count { ticks: self.ticks };
        let outcome = count.process(t, p);
        self.ticks = count.ticks;
        outcome
    }
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if let [_, flag, path] = &args[..]
        && flag == "--lock"
    {
        let bytes = jcs::to_vec(&descriptor::descriptor::<Faulty>().unwrap()).unwrap();
        let lock = descriptor::lock(&bytes, &Default::default()).unwrap();
        std::fs::write(path, jcs::to_vec(&lock).unwrap()).unwrap();
        println!("{}", descriptor::sha256(&bytes));
        return std::process::ExitCode::SUCCESS;
    }
    mfdk::run::<Faulty>()
}
