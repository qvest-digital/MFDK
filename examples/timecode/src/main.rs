//! The timecode generator's binary: its soft-rt pull loop, which runs
//! each tick through the entry point golden mode runs.

fn main() -> std::process::ExitCode {
    mfdk::run_pull::<mfdk_example_timecode::TcGen, _>(|pull, signal| {
        loop {
            let mut tick = pull.next_tick()?;
            tick.run(|t, p| signal.process(t, p))?;
            tick.commit();
        }
    })
}
