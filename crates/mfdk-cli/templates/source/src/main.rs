//! {{name}}'s binary and its soft-rt pull loop.

fn main() -> std::process::ExitCode {
    mfdk::run_pull::<{{crate}}::Generator, _>(|pull, signal| {
        loop {
            let mut tick = pull.next_tick()?;
            tick.run(|t, p| signal.process(t, p))?;
            tick.commit();
        }
    })
}
