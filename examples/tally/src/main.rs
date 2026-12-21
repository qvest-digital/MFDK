fn main() -> std::process::ExitCode {
    mfdk::run_pull::<mfdk_example_tally::Tally, _>(|pull, signal| {
        loop {
            let mut tick = pull.next_tick()?;
            tick.run(|t, p| signal.process(t, p))?;
            tick.commit();
        }
    })
}
