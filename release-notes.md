:robot: I have created a release *beep* *boop*
---


## 0.1.0 (2026-12-21)


###   BREAKING CHANGES

* **golden:** CI imports require rows with a matching source digest.
* **runtime:** issue the peer leaf from the instance CA
* **chart:** generate the peer CA at install, render no leaves
* **replica:** the <release>-<component>-peer-tls Secret is no longer rendered or mounted.
* **runtime:** record crashes on the pull and replay threads
* **runtime:** `mfdk_rt::replay::Log::advance` takes an `Option<&mut Armed>` and `Log` gains `applied`, `replay::Attempt` gains the `armed` field, `fault::Call` gains `replay`, `replay::Log::ran` takes no fault flag and `replay::End` gains `Fault`, `join::Failed` gains `Fault { stage, at }` and `join::Replay::ran` takes no fault flag while `join::Replay::halt` is removed, `class3::Reducing::advance` takes an `Option<&mut Armed>` and returns `join::Failed`, `class3::core_request` takes the boundary of a fault an earlier attempt caught, and `fault::LEN` grows by the format byte while `fault::Record::open` refuses a record of another format or an unknown flag bit, and `class3::Joiner` gains the `obs` field.
* **runtime:** reducer::Reducer::start takes the commands together with the fault record and the recorded fault, as one tuple.
* **runtime:** replica::Capped and Schedule::raise_margin are removed; Replica::lead takes the lane's &Schedule<M> and needs M: IndexMath + Copy; Schedule::set_margin sets the margin either way; observe::Timings::new takes the catch-up budget.
* **rt:** schedule::Lateness.write and .earliest are i64; timing::hashed takes only the resolved timing.
* **runtime:** `Reduction::reduce` and the `Reducer`'s `step` and `restart` take an `Option<&mut Armed>` that each `reduce` call is entered on; a caller without a fault record passes `None`.
* **replica:** read the inputs in a Restart that finds no marker
* **runtime:** name each input's floor source and alert the default
* **replica:** /status requires floorSource and Marker carries Starting.
* **obs:** a parameter named `metrics` is refused, and Report::Tick gains the field `written`.
* **replica:** restart::Me gains marked, Rejoin::new takes marked
* **runtime:** a set's first start exits 78 history_short on an input whose flow holds less history than its reader needs, InputChanges::at and LogOfOne::append take a Fit, and inputs::run takes the lane's margin in force.
* **replica:** rejoin::CAUSES gains diverged.
* **replica:** Timings::observe takes the committed flows' Floors, Upstream.w is i64, and Setup takes the input floor rule.
* **runtime:** Timings::new takes the raise allowance; FlowDef.lateness is Option<(i64, i64)> and FlowDef has its_shift.
* **replica:** Class gains Resync; Verdict, Candidate gain fields.
* **c:** `mfdk_c::bindings::mfdk_function` gains `process_pull`; the C ABI is additive at minor 6.
* **runtime:** start a restart past the booked write-ahead
* **replica:** replica::Setup takes ahead_ns, the booked write-ahead.
* **rt:** depth is 1 or 2; a descriptor declaring depth 3 is refused.
* **api:** say which commands are enabled and what the view is as of
* **api:** `Backend` gains `admission`, which reads the enabled commands and, when asked, the pending ones, and `admitted`.
* **replica:** the replica store format is 3; a store of format 2 is refused.
* **api:** snapshot format 7 carries the view's change boundary, and GET /api/v1/state names the view by the boundary it last changed at.
* **runtime:** mfdk_runtime::obs hold_start takes a Hold, and a followed lane refused for its inputs' definitions no longer exits 78
* **replica:** a followed flow is stamped by the building entry's latest lead while building; Observed::entered is new; snapshot format 6
* **api:** mfdk_api's Authenticator holds state and serves sign-in
* **api:** GET /api/v1/state answers {cursor, view} with an opaque string cursor, and min_cursor takes that string.
* **replica:** contact::Known replaces slack_sent with committed_ns, the instant this voter first knew the entry's commit.
* Class3 takes the reset plan's slot as `reset`
* **runtime:** the replica wire, timeline::Reduced and Setup change
* **describe:** a set whose domain with an output is deeper than 1 hashes anew once, so its upgrade halts at exit 78 and it is booked anew.
* **describe:** a parameter named `timing` is refused, and a set whose component declares a non-zero initial offset hashes anew once, so its upgrade halts at exit 78 and it is booked anew.
* **runtime:** lead and inputs take followed inputs; snapshot format 5
* **replica:** decide restart empty by the six restart rules
* **runtime:** restart a set empty when its voters lost a majority
* **replica:** the snapshot format is 4
* **replica:** the log entry format and command digests change
* **runtime:** arrivals::observe takes a seen callback, Liveness::observe takes the committed state, and Replica and Reducer gain the seen and inputs fields.
* **runtime:** lock and check_lock carry extension pins, mfdk_ext_v1 gains a version member, and start refuses a lock whose pins differ from the linked versions
* **describe:** Harness::input takes an input port or family member, Booking gains the members field, History gains the required members method, and InputState gains the Unbooked variant.
* **obs:** refuse function names the runtime's series take
* describe and the descriptor schema refuse a function named mfdk, mxl or otlp, alone or before a hyphen, or named after a subsystem of the runtime's event catalogue.
* **runtime:** replica::fence takes the Shadow hasher of the lane.
* **runtime:** export metrics and write the log as JSON lines
* **runtime:** the runtime logs JSON lines on stdout instead of text on stderr, a declared metric or log event name is lower-case letters, digits and underscores, and a log event field may not repeat or name a record key.
* **runtime:** class3::Joiner takes a reducer::Reduction in place of params, and Replica::horizon replaces Replica::applied.
* **rt:** prefault a replayed state before the tick thread takes it
* **rt:** leave a tick the commands halt unprocessed in a replay
* **rt:** take a panic on the replay as the tick thread takes it
* **runtime:** replay::run takes a touch for the state before each offer, replay::Log gains halts and ran, and replay::End::Fault and join::Failed::Fault are removed.
* **runtime:** Replica::state_missing is replaced by Replica::built, and host::Signal holds a boxed state and an optional Class3, is a hard::Step and no longer implements Debug.
* **runtime:** halt a restarted replica on its fault record
* **runtime:** Reducer::new takes the tick's block and the applied ring, replica::fence takes the applied ring's consuming end, Replica::lead takes a Capped schedule, and Replica has a new pub field, recorded.
* **rt:** copy and hand off class-3 state on the tick thread
* **describe:** refuse an unbounded component that derives no Snapshot
* **describe:** run an unbounded redundant component at depth 1
* **describe:** bound a donor's copy by its tick's latest settle
* **macros:** hard::run's process takes the tick's number before the tick, describe refuses an unbounded component whose type does not derive mfdk::Snapshot or that offers lockstep or 2 + W above depth 1, and admission bounds a donor's copy by tau - C - w on video and data and min(tau, max(b, tau - w)) - C on audio.
* **rt:** mfdk_rt::lane::Reason gains the variant Clock; mfdk_rt::clock::Clock requires sleep(ns), and Clock::sleep_until takes an at_most bound as its second argument.
* **runtime:** mfdk_runtime::run and run_pull require F::Config: Sync and F::State: Clone + PartialEq + Send; mfdk_rt::params::Slot::params is an Option and Taker::take returns Take; mfdk_replica::timeline::Reduced holds state as an Option and failed; mfdk_rt::lane::Reason has a Halted variant.
* **replica:** back off a joiner only while it reports too slow
* **rt:** replay::End::Stopped carries the tick of an offer still out, replay::Attempt carries the replay's start instant, and join::Failed gains Fpenv, Apart and Fault.
* **replica:** stamp fault Voids in a given term, expose the halt
* **runtime:** halt a replica on a panic in process, without an exit
* **rt:** Leader::faults takes the term and a capped callback given the contact core, replica::fence also returns the Catch, and Replica::lead takes the lane's schedule.
* **runtime:** a replica's SIGTERM runs its departure, up to its grace, before the lane stops, and Witness::run is removed.
* **replica:** number audio units by page and judge them on the leader
* **replica:** withhold::Computed.unit_start becomes Computed.unit, a withhold::Unit, which Contact::unit_resume and Contact::await_unit take.
* **runtime:** report the engine's key and watch the control threads
* **replica:** start::Replica carries the engine's compatibility key and versions.
* **runtime:** baseline::Naming::name takes the naming's apply point, and store::Store::held returns a Result.
* **runtime:** mfdk_runtime::start::Booking gains the public field replica.
* **describe:** lend several grain outputs of a tick at once
* **rt:** PullTick::commit returns Option<Fate>, pull::run returns the body's result, Error::PullAudio is gone, and Outputs requires grains.
* **rt:** lock memory once the lane is built and prefaulted
* **runtime:** Booking ports are Booked; only setup::lock locks memory
* **replica:** Body gains FaultVerdict, whose Void carries its apply point, Report gains fault, withhold::Computed gains halted, the reduce of Commands::advance returns impl Into<Reduced>, and snapshots move to format 2.
* **replica:** contact reports carry snapshot_index, store::Change gains Saved, which observe also sends for the snapshot held, Error gains LogStranded and Stopped, and TypeConfig's snapshot data is state::SnapshotBytes.
* **replica:** refuse a core above the declared signal state size
* **describe:** an unbounded component declares signal_state_max_bytes, and Endpoint::donate and Network::core take the largest core size.
* **rt:** Domain::grain_writer and sample_writer take over a held flow of the same definition, Error::ForeignWriter is another process's commit and exits 73, and Stop gains Foreign.
* **replica:** the report gains departing and the log Body gains Departure.
* **golden:** report a panic in reduce as a fault, not a crash
* **rt:** replay::End and the offline harness's Error each gain a Fault variant.
* **rt:** params::Change gains the committed flow and is no longer Copy, nor is params::Unpushed, replay::Log gains a required change method, replay::History required change and digest methods, and replay::End an Apart variant.
* **rt:** the Inputs trait requires state and source, InputSpec and OutputSpec gain constant, and Read::Missing also stands for an input the set took down or refused without a fill.
* **replica:** contact::Contact::committed_units is removed.
* **replica:** Body::InputFlow carries a digest and an optional definition, Observed::flow and Observed::history are schedules, majority takes the voter count, and history_fits is replaced by read_window and Observed::join_history.
* **replica:** carry a donor's core on the transfer channel
* **replica:** wire::Call gains a Core variant and wire::Answer gains Core and CoreChunk variants.
* **describe:** reduce::apply returns reduce::Fault instead of codec::Error.
* **rt:** render black fills, check frame caps, resolve geometry
* **mxl:** mfdk_rt::lane::InputSpec gains the public field frame and mfdk_rt::lane::Error the variant Frame, so a struct literal without the field or an exhaustive match without the variant no longer compiles.
* **replica:** report::Report gains revision; report::Own gains key, versions, config_hash, built, filling and diverged; entry::Body::Baseline gains key and versions; observe::Observed::baselines holds baseline::Named; baseline::start_bound takes the end of the first unit and returns Option<u64>; baseline::Candidate gains committing, key, versions and revision; baseline::Naming::next and Naming::committed are replaced by Naming::name; withhold::Computed gains boundary.
* **rt:** lane::Reason gains Fpenv, the reason a replicated tick computed without the denormal mode is withheld with.
* **replica:** bind stores and snapshots to the config hash
* **replica:** settle and restore the contact core at an install
* **replica:** Commands::new takes the config hash; Error gains ConfigHash; store::Change gains Installed; Observed gains baselines; a Commands snapshot starts with its format and the config hash.
* **describe:** give a tick audio and event views
* **rt:** Inputs and Outputs require samples and events, and the envelope module moves from mfdk-mxl to mfdk-describe, re-exported at its old path.
* **replica:** verify each voter's clock against a majority
* **replica:** verify bit-exact outputs per merge unit
* **replica:** observe timing, input liveness and clock outliers
* **replica:** `contact::Histogram` moves to `mfdk_time::window`; `Contact::record_jitter` takes the sample time; `contact::Timing` gains `m`; `withhold::Computed` gains `clock_verified` and `unit_start`; `report::Own` gains `tai_offset_s`, `stepped_at`, `clock_verified`, `required_g`, `required_m` and `readable`; `report::Report` gains `units` and `inputs`; `entry::Body` gains `UnitVerdict`, `Timing`, `InputLiveness`, `InputHistory`, `InputFlow` and `ClockVerdict`; the state snapshot carries the observations.
* **mxl:** tag a flow with its write lateness
* **rt:** add the tick schedule, params feed and writer token
* **describe:** Component requires process, the function attribute implements Entry, and FlowDef has the field lateness.
* **replica:** decide unresolved commands and name the rank order
* **describe:** apply commands through the emitted entry points
* **replica:** the contact report, the entry body and the snapshot encoding change, so replicas of this build cannot read those of an earlier one; `Body` gains `Decide` and `Baseline`, `Commands::due` is replaced by `Commands::advance`, `Contact::forget_through` takes `now`, `contact::Known` gains `restored`, `store::Change` gains `Restored` and `Committed`, and `apply` requires `EntryPoints`.
* **describe:** count the event envelope headers in an output's size
* **mxl:** an event output whose envelope exceeds its maxBytes is refused.
* **describe:** refuse a rate parameter without rates in every profile
* **describe:** require rates everywhere, key on extension pins
* **describe:** key on content-affecting extensions' version and digest
* **describe:** describe refuses a rate parameter without rates in every profile, Core gains extensions, compatibility_key returns a Result, Extension::new is content-affecting with not_content_affecting replacing content_affecting, and every compatibility key value changes because it takes the version and digest of each content-affecting extension.
* **describe:** add the reducer to Component
* **replica:** State::apply takes the log id and an optional body and returns a Result, report::Own gains processed and build_ns, and Component requires Params, reduce and derive.
* **describe:** add change-class rules, admission checks and digests
* **describe:** take an accelerator arch from a key string parameter
* **describe:** Backend::Accelerator takes an Arch, command entries and the lock carry digests, plan takes the claim's family members and returns a Result and accept takes a flow, a redundant rate parameter needs rates, and describe refuses more declarations.
* **describe:** add the describe builder, descriptor and lock

### Features

* **alerts:** warn before a peer CA or leaf expires ([f9cf173](https://github.com/qvest-digital/MFDK/commit/f9cf17387f8ffdd4a9574a64418b5b5f1860d761))
* **alerts:** warn when a declared secret fails to reload ([f9cf173](https://github.com/qvest-digital/MFDK/commit/f9cf17387f8ffdd4a9574a64418b5b5f1860d761))
* answer health probes, ship dashboards and alert rules ([af848db](https://github.com/qvest-digital/MFDK/commit/af848db77c368556430c2c37b835646965cdd225))
* **api:** add the command HTTP API with problems and OpenAPI ([#73](https://github.com/qvest-digital/MFDK/issues/73)) ([9ee4999](https://github.com/qvest-digital/MFDK/commit/9ee4999c28d06dfb0ec962cee9e1c27a82e7f01b))
* **api:** say on a stream's status whether its replica is reachable ([ace40d1](https://github.com/qvest-digital/MFDK/commit/ace40d1543e1a990c562233bb18483b29ef154f3))
* **api:** say which commands are enabled and what the view is as of ([ace40d1](https://github.com/qvest-digital/MFDK/commit/ace40d1543e1a990c562233bb18483b29ef154f3))
* **api:** serve the view and its cursor ([f1789cd](https://github.com/qvest-digital/MFDK/commit/f1789cd5904b06141962caeb7e1d503ad7669bcd))
* **api:** stream the commands still to apply ([ace40d1](https://github.com/qvest-digital/MFDK/commit/ace40d1543e1a990c562233bb18483b29ef154f3))
* **api:** stream the view and name it by its last change ([2b94770](https://github.com/qvest-digital/MFDK/commit/2b94770cd734a8489e5b294a6edf033aeb52a82f))
* **api:** take commands and cancels over the view stream ([ace40d1](https://github.com/qvest-digital/MFDK/commit/ace40d1543e1a990c562233bb18483b29ef154f3))
* **api:** take the instance token beside oidc sign-in ([35ba115](https://github.com/qvest-digital/MFDK/commit/35ba115095eb36f1e90fcd7e22e535d3877facec))
* **api:** verify OIDC tokens, sign browsers in and audit writes ([35ba115](https://github.com/qvest-digital/MFDK/commit/35ba115095eb36f1e90fcd7e22e535d3877facec))
* **c:** add audio, event, signal state and pull calls to the C ABI ([#77](https://github.com/qvest-digital/MFDK/issues/77)) ([9e0a9e3](https://github.com/qvest-digital/MFDK/commit/9e0a9e34106063c2ded4c094be20ca0c6eb7a5da))
* **c:** add mfdk_secret to read a declared secret from C ([f9cf173](https://github.com/qvest-digital/MFDK/commit/f9cf17387f8ffdd4a9574a64418b5b5f1860d761))
* **c:** add process_pull, a tick callback that may wait ([99e26f4](https://github.com/qvest-digital/MFDK/commit/99e26f4306e1b5edd6952769406de7182f120ed3))
* **c:** add the C ABI, mfdk.h and libmfdk.so ([#71](https://github.com/qvest-digital/MFDK/issues/71)) ([fc5a81a](https://github.com/qvest-digital/MFDK/commit/fc5a81a5d67cb671c1a0303d86afe5026206e3fc))
* **chart:** generate function charts and add the mfdk-chart library ([257ec90](https://github.com/qvest-digital/MFDK/commit/257ec90b573d18131c81f5e9a56fa775e405512a))
* **chart:** generate the peer CA at install, render no leaves ([f9cf173](https://github.com/qvest-digital/MFDK/commit/f9cf17387f8ffdd4a9574a64418b5b5f1860d761))
* **chart:** mount the Secret of each declared secret ([f9cf173](https://github.com/qvest-digital/MFDK/commit/f9cf17387f8ffdd4a9574a64418b5b5f1860d761))
* **chart:** pass the memory file system types of the MXL domain ([185f660](https://github.com/qvest-digital/MFDK/commit/185f660f6960cad00da61f95751397cc446f8adf))
* **chart:** render a function's chart from the CLI and document it ([#170](https://github.com/qvest-digital/MFDK/issues/170)) ([6cfd596](https://github.com/qvest-digital/MFDK/commit/6cfd596ded3aa1369cecf2e8a266a64eff62c6f4))
* **chart:** render MFDK's alert rules and dashboard on request ([#176](https://github.com/qvest-digital/MFDK/issues/176)) ([9bf8b97](https://github.com/qvest-digital/MFDK/commit/9bf8b97bfbdc0f2d6986c5292f99a177ef8b0da5))
* **chart:** render the command API's sign-in from auth and oidc values ([35ba115](https://github.com/qvest-digital/MFDK/commit/35ba115095eb36f1e90fcd7e22e535d3877facec))
* **chart:** render the roll gate and what a replica needs to start ([c6c7b0b](https://github.com/qvest-digital/MFDK/commit/c6c7b0b617d19d7ccb8b49055cb82ef43bed12a3))
* **chart:** size engine memory for the declared signal state ([25ad66a](https://github.com/qvest-digital/MFDK/commit/25ad66a70a7ba5a7a9188b313a40f67dfb6160b2))
* **check:** accept a released command change marked breaking ([34f944a](https://github.com/qvest-digital/MFDK/commit/34f944aeb960b744601cfecab0097b18b35d1ecf))
* **check:** hold released commands to the release's version rule ([34f944a](https://github.com/qvest-digital/MFDK/commit/34f944aeb960b744601cfecab0097b18b35d1ecf))
* **ci:** add a reusable function-release workflow ([114cb61](https://github.com/qvest-digital/MFDK/commit/114cb61378eca5a5dcd5b60b3da16dbf923761e3))
* **ci:** attest a release and compare it with the previous one ([34f944a](https://github.com/qvest-digital/MFDK/commit/34f944aeb960b744601cfecab0097b18b35d1ecf))
* **cli:** add mfdk check ([#122](https://github.com/qvest-digital/MFDK/issues/122)) ([d29b4fd](https://github.com/qvest-digital/MFDK/commit/d29b4fd0ac148eb40e4dbd650700f2a5ec2ed1ce))
* **cli:** add mfdk new for Rust functions ([#106](https://github.com/qvest-digital/MFDK/issues/106)) ([f038570](https://github.com/qvest-digital/MFDK/commit/f038570b2a8172b22fb6c2db3418e5a03f43ec92))
* **client:** resume Rust control streams across replicas ([#204](https://github.com/qvest-digital/MFDK/issues/204)) ([1574400](https://github.com/qvest-digital/MFDK/commit/157440012173012e2f759b1f80864f366c607812))
* **cli:** scaffold a Dockerfile and carry mfdk in the builder ([#114](https://github.com/qvest-digital/MFDK/issues/114)) ([f30b330](https://github.com/qvest-digital/MFDK/commit/f30b33065e53a5394512686ab34dd29a12489a64))
* **c:** pin a software libm for C and add the C harness ([#74](https://github.com/qvest-digital/MFDK/issues/74)) ([29db888](https://github.com/qvest-digital/MFDK/commit/29db888f07f3b44f197b67b82e4e1b0f51bd91f5))
* **describe:** add change-class rules, admission checks and digests ([f7b35d7](https://github.com/qvest-digital/MFDK/commit/f7b35d75e511a3d9ffce00aa37b42809b78c86cf))
* **describe:** add JSON Schemas for the descriptor and the lock ([e5a732f](https://github.com/qvest-digital/MFDK/commit/e5a732ff26313356124348631c4fb72fe2eb917e))
* **describe:** add NoCommands for a function without commands ([3189465](https://github.com/qvest-digital/MFDK/commit/31894656c7493db771a38c1c8432ac218626bb10))
* **describe:** add process and the tick interface ([c9796af](https://github.com/qvest-digital/MFDK/commit/c9796afabe347c447e98a8896a4cd52c9f486f25))
* **describe:** add Rust types and traits for declarations ([23e3874](https://github.com/qvest-digital/MFDK/commit/23e387442b59888a4d3b264626bdf78ef36f4bc8))
* **describe:** add the ahead declaration and the timing keys ([53b45ac](https://github.com/qvest-digital/MFDK/commit/53b45ace9169f655514c048b5e36e7ef29d14f2a))
* **describe:** add the describe builder, descriptor and lock ([e5a732f](https://github.com/qvest-digital/MFDK/commit/e5a732ff26313356124348631c4fb72fe2eb917e))
* **describe:** add the reducer to Component ([8b02dc1](https://github.com/qvest-digital/MFDK/commit/8b02dc14c7c5e6e7910206795e8a4610d3ade990))
* **describe:** add type vocabulary, canonical codec and JCS ([#2](https://github.com/qvest-digital/MFDK/issues/2)) ([7c57b86](https://github.com/qvest-digital/MFDK/commit/7c57b8694a069f1eda2febc68774ff38f8b031f3))
* **describe:** apply commands through the emitted entry points ([6ddb5d9](https://github.com/qvest-digital/MFDK/commit/6ddb5d9ae0a8bbdd9af6e5c87f69399cbad029bf))
* **describe:** catch a panic in reduce or derive as a fault ([28a14d3](https://github.com/qvest-digital/MFDK/commit/28a14d3bf0954d50749a1991414a96baad09f559))
* **describe:** check the latency bound with a measured wake jitter ([5b20858](https://github.com/qvest-digital/MFDK/commit/5b208586d47051e78e380d415d6c7045cc8d822d))
* **describe:** count the event envelope headers in an output's size ([6e51d1a](https://github.com/qvest-digital/MFDK/commit/6e51d1a3db1fb3e5a264ae73db7abc3210f3a812))
* **describe:** declare and copy a class-3 component's signal state ([25ad66a](https://github.com/qvest-digital/MFDK/commit/25ad66a70a7ba5a7a9188b313a40f67dfb6160b2))
* **describe:** declare rt.strict and rt.require fifo ([185f660](https://github.com/qvest-digital/MFDK/commit/185f660f6960cad00da61f95751397cc446f8adf))
* **describe:** give a tick audio and event views ([aa9f839](https://github.com/qvest-digital/MFDK/commit/aa9f8392895f01df2fecb61f240e27ce33bdd462))
* **describe:** give constant fill content and planned caps by port ([185f660](https://github.com/qvest-digital/MFDK/commit/185f660f6960cad00da61f95751397cc446f8adf))
* **describe:** hash the depth of a domain with outputs ([a7ab19c](https://github.com/qvest-digital/MFDK/commit/a7ab19c43b199973bd8afac2bf940e7235210556))
* **describe:** key on content-affecting extensions' version and digest ([a1f46cd](https://github.com/qvest-digital/MFDK/commit/a1f46cd8f93ac2d37ff65aace98958035ef0e432))
* **describe:** lend several grain outputs of a tick at once ([0f44378](https://github.com/qvest-digital/MFDK/commit/0f44378e24603e138f1a462ecf32bc299e46f69b))
* **describe:** mark a breaking parameter's default provisional ([f7b35d7](https://github.com/qvest-digital/MFDK/commit/f7b35d75e511a3d9ffce00aa37b42809b78c86cf))
* **describe:** reach family members from a tick ([7b12b68](https://github.com/qvest-digital/MFDK/commit/7b12b68bab5045118c285ebdc6fbc6a50e4977d5))
* **describe:** read a vocabulary form back into its type ([257ec90](https://github.com/qvest-digital/MFDK/commit/257ec90b573d18131c81f5e9a56fa775e405512a))
* **describe:** refuse a rate parameter without rates in every profile ([a1f46cd](https://github.com/qvest-digital/MFDK/commit/a1f46cd8f93ac2d37ff65aace98958035ef0e432))
* **describe:** refuse an unbounded component that derives no Snapshot ([0ea8c01](https://github.com/qvest-digital/MFDK/commit/0ea8c0154b6da818425adf1795891d2fb58f256d))
* **describe:** require rates everywhere, key on extension pins ([a1f46cd](https://github.com/qvest-digital/MFDK/commit/a1f46cd8f93ac2d37ff65aace98958035ef0e432))
* **describe:** resolve a claim's port names into family members ([f7b35d7](https://github.com/qvest-digital/MFDK/commit/f7b35d75e511a3d9ffce00aa37b42809b78c86cf))
* **describe:** run an unbounded redundant component at depth 1 ([0ea8c01](https://github.com/qvest-digital/MFDK/commit/0ea8c0154b6da818425adf1795891d2fb58f256d))
* **describe:** take an accelerator arch from a key string parameter ([f7b35d7](https://github.com/qvest-digital/MFDK/commit/f7b35d75e511a3d9ffce00aa37b42809b78c86cf))
* **domain-runtime:** build libmxl per arch and bind it in mxl-sys ([de9da5f](https://github.com/qvest-digital/MFDK/commit/de9da5fbe0a50b7284eb28c59a1b09318c1ff28e))
* **examples:** add a per-channel gain with timed ramps ([#83](https://github.com/qvest-digital/MFDK/issues/83)) ([337b880](https://github.com/qvest-digital/MFDK/commit/337b880c8fc03c9654feccd1b85fcabe8b362cbe))
* **examples:** add a v210 video pass-through ([3189465](https://github.com/qvest-digital/MFDK/commit/31894656c7493db771a38c1c8432ac218626bb10))
* **golden:** add golden rows, golden mode and mfdk bless ([91cf2c2](https://github.com/qvest-digital/MFDK/commit/91cf2c24897737dbe1f2a7219aa3ba3060c9d955))
* **golden:** report a panic in reduce as a fault, not a crash ([9cac21d](https://github.com/qvest-digital/MFDK/commit/9cac21d4f4d1cf4d12a971146d5d9ee14fbc304c))
* **golden:** run audio and v210 video ports in the harness ([#80](https://github.com/qvest-digital/MFDK/issues/80)) ([da20763](https://github.com/qvest-digital/MFDK/commit/da207637794e788578612b332671b15e4c7a831b))
* **images:** add the builder image and the accelerator flavour ([#96](https://github.com/qvest-digital/MFDK/issues/96)) ([30a4547](https://github.com/qvest-digital/MFDK/commit/30a4547f8feae61d623ca933131de62d87985a86))
* **images:** add the SBOM, crate notices and a CVE gate ([#103](https://github.com/qvest-digital/MFDK/issues/103)) ([aeae83a](https://github.com/qvest-digital/MFDK/commit/aeae83a497a09acd1ea549ad9372426a46a17276))
* **images:** build a builder for the host's arch alone ([#121](https://github.com/qvest-digital/MFDK/issues/121)) ([e8291dd](https://github.com/qvest-digital/MFDK/commit/e8291dda96fd85c95843475eabf67ad8699318ee))
* **images:** build the runtime and witness images with a smoke ([#92](https://github.com/qvest-digital/MFDK/issues/92)) ([dd89a2e](https://github.com/qvest-digital/MFDK/commit/dd89a2e8303695663d26fd7a012b179277190faa))
* **kind:** add the engine, witness and configuration kind cases ([#145](https://github.com/qvest-digital/MFDK/issues/145)) ([7d13baa](https://github.com/qvest-digital/MFDK/commit/7d13baa7cbe27dd89c842be1148e14e09d226743))
* **kind:** add the kind runner with bring-up and cold-install cases ([#111](https://github.com/qvest-digital/MFDK/issues/111)) ([be12d95](https://github.com/qvest-digital/MFDK/commit/be12d9572080e2c8abec636f69079fca42b6c6d8))
* **lint:** add the compute crate's determinism lints ([d30f56c](https://github.com/qvest-digital/MFDK/commit/d30f56c89a862f365cd2500ddaac3c71b50b842a))
* **macros:** add the declaration derives and #[mfdk::function] ([23e3874](https://github.com/qvest-digital/MFDK/commit/23e387442b59888a4d3b264626bdf78ef36f4bc8))
* **macros:** derive mfdk::Snapshot for a function's signal state ([25ad66a](https://github.com/qvest-digital/MFDK/commit/25ad66a70a7ba5a7a9188b313a40f67dfb6160b2))
* **macros:** reach a function's signal state as a snapshot ([0ea8c01](https://github.com/qvest-digital/MFDK/commit/0ea8c0154b6da818425adf1795891d2fb58f256d))
* **mfdk:** run functions offline in a test harness ([91cf2c2](https://github.com/qvest-digital/MFDK/commit/91cf2c24897737dbe1f2a7219aa3ba3060c9d955))
* **mxl:** add the digest of a flow definition ([ba917ae](https://github.com/qvest-digital/MFDK/commit/ba917ae0c52f105d5e974d920ca7c589aa6f5819))
* **mxl:** hold a tick's grain open and write a block from staging ([aa9f839](https://github.com/qvest-digital/MFDK/commit/aa9f8392895f01df2fecb61f240e27ce33bdd462))
* **mxl:** read and write MXL flows by index ([6e51d1a](https://github.com/qvest-digital/MFDK/commit/6e51d1a3db1fb3e5a264ae73db7abc3210f3a812))
* **mxl:** resolve output geometry, check frame caps, render black ([6c16345](https://github.com/qvest-digital/MFDK/commit/6c163452e83f411a208f034ed31d480825804d05))
* **mxl:** tag a flow with its write lateness ([c9796af](https://github.com/qvest-digital/MFDK/commit/c9796afabe347c447e98a8896a4cd52c9f486f25))
* **obs:** alert on a refused roll ([c6c7b0b](https://github.com/qvest-digital/MFDK/commit/c6c7b0b617d19d7ccb8b49055cb82ef43bed12a3))
* **obs:** export the commit window of outputs and inputs ([22d25fe](https://github.com/qvest-digital/MFDK/commit/22d25fe45a1509b4d0ff4eabf9f83e9d99426190))
* **obs:** refuse function names the runtime's series take ([af848db](https://github.com/qvest-digital/MFDK/commit/af848db77c368556430c2c37b835646965cdd225))
* **obs:** say in /replicas whom a replica hears directly ([c6c7b0b](https://github.com/qvest-digital/MFDK/commit/c6c7b0b617d19d7ccb8b49055cb82ef43bed12a3))
* **obs:** write audit records past the event rate limit ([35ba115](https://github.com/qvest-digital/MFDK/commit/35ba115095eb36f1e90fcd7e22e535d3877facec))
* **replica:** add command entries, stamping and admission ([8b02dc1](https://github.com/qvest-digital/MFDK/commit/8b02dc14c7c5e6e7910206795e8a4610d3ade990))
* **replica:** add the shadow state to the contact core ([b9940f3](https://github.com/qvest-digital/MFDK/commit/b9940f3f827ea6f8a11a5d50885464deaae661ad))
* **replica:** add the voter store, peer channels and openraft checks ([#3](https://github.com/qvest-digital/MFDK/issues/3)) ([e1e6967](https://github.com/qvest-digital/MFDK/commit/e1e696787169d28f217b154e3ef294a4b84b5ee8))
* **replica:** add the witness voter ([b0221ab](https://github.com/qvest-digital/MFDK/commit/b0221ab73f54d530ee3bd9487de6ab0fb5472f0b))
* **replica:** back off a joiner only while it reports too slow ([b2f919d](https://github.com/qvest-digital/MFDK/commit/b2f919d1023152a00896e212bbfd452c1836d6c0))
* **replica:** bind each peer certificate to its slot ([f9cf173](https://github.com/qvest-digital/MFDK/commit/f9cf17387f8ffdd4a9574a64418b5b5f1860d761))
* **replica:** bind snapshots to the config hash and restore on join ([b9940f3](https://github.com/qvest-digital/MFDK/commit/b9940f3f827ea6f8a11a5d50885464deaae661ad))
* **replica:** bind stores and snapshots to the config hash ([b9940f3](https://github.com/qvest-digital/MFDK/commit/b9940f3f827ea6f8a11a5d50885464deaae661ad))
* **replica:** carry a donor's core on the transfer channel ([dadfdb9](https://github.com/qvest-digital/MFDK/commit/dadfdb92e8f0b430e0e286a925316c5b37c30e02))
* **replica:** carry a group epoch on every frame, mark bootstrap ([df01b69](https://github.com/qvest-digital/MFDK/commit/df01b697759259a963a27f6fc06dd45aa8abd775))
* **replica:** commit or withhold each tick on contact evidence ([6ddb5d9](https://github.com/qvest-digital/MFDK/commit/6ddb5d9ae0a8bbdd9af6e5c87f69399cbad029bf))
* **replica:** count rejoins by cause in the restart record ([a277aff](https://github.com/qvest-digital/MFDK/commit/a277aff52cc66082125c980f56b163bdc7616c94))
* **replica:** decide a command engine voters faulted on ([28a14d3](https://github.com/qvest-digital/MFDK/commit/28a14d3bf0954d50749a1991414a96baad09f559))
* **replica:** decide restart empty by the six restart rules ([df01b69](https://github.com/qvest-digital/MFDK/commit/df01b697759259a963a27f6fc06dd45aa8abd775))
* **replica:** decide unresolved commands and name the rank order ([6ddb5d9](https://github.com/qvest-digital/MFDK/commit/6ddb5d9ae0a8bbdd9af6e5c87f69399cbad029bf))
* **replica:** depart through a gated Departure entry ([0ead499](https://github.com/qvest-digital/MFDK/commit/0ead49962434369fe8bc8d99af98a395edecc9fa))
* **replica:** enter input history and the majority's flow digest ([5ea06c4](https://github.com/qvest-digital/MFDK/commit/5ea06c4523ec84bd3f3f70e03f902870ce34d522))
* **replica:** exchange contact reports and fence each tick ([0228f88](https://github.com/qvest-digital/MFDK/commit/0228f880d5f407c5800d5ec1b350a6ad4bfff394))
* **replica:** halt on a fault and decide it on the leader ([929aef0](https://github.com/qvest-digital/MFDK/commit/929aef0669e3c007efdb92ba8ca0e14e8574fe88))
* **replica:** join a class-3 replica by core transfer and replay ([dadfdb9](https://github.com/qvest-digital/MFDK/commit/dadfdb92e8f0b430e0e286a925316c5b37c30e02))
* **replica:** judge and delete a pod a revert left behind ([7db33a4](https://github.com/qvest-digital/MFDK/commit/7db33a4316b33dcdb8d6168a38caea2542419c86))
* **replica:** keep an input's arrivals until 10^4 of them count ([79c4034](https://github.com/qvest-digital/MFDK/commit/79c403420d6ead961b3212ed4120ca6a1d6ba8ca))
* **replica:** key the bootstrap marker by the instance's identity ([#179](https://github.com/qvest-digital/MFDK/issues/179)) ([5738555](https://github.com/qvest-digital/MFDK/commit/57385551133393596ea7ffc5755e7a2cb02ca078))
* **replica:** name no keyless replica beside a keyed one ([609daa3](https://github.com/qvest-digital/MFDK/commit/609daa31baaf03ef34cd74a9a5e59b6c4cecf892))
* **replica:** name the baseline with its compatibility key ([b04ca50](https://github.com/qvest-digital/MFDK/commit/b04ca502b183dd460ab6e75aee6e70140b4e7858))
* **replica:** number audio units by page and judge them on the leader ([8e847cf](https://github.com/qvest-digital/MFDK/commit/8e847cfa8d7dc5643d0599b72aa9d4e079dc7fbb))
* **replica:** observe timing, input liveness and clock outliers ([5b20858](https://github.com/qvest-digital/MFDK/commit/5b208586d47051e78e380d415d6c7045cc8d822d))
* **replica:** plan membership steps of two voters ([b04ca50](https://github.com/qvest-digital/MFDK/commit/b04ca502b183dd460ab6e75aee6e70140b4e7858))
* **replica:** raise the margin to each committed input flow's floor ([342f8e0](https://github.com/qvest-digital/MFDK/commit/342f8e020f97cffc19dd23be126a230263cb45d9))
* **replica:** read the StatefulSet that classifies a departure ([926e8bc](https://github.com/qvest-digital/MFDK/commit/926e8bc226213eca86f1f3371fa90fefff13841a))
* **replica:** refuse a core above the declared signal state size ([25ad66a](https://github.com/qvest-digital/MFDK/commit/25ad66a70a7ba5a7a9188b313a40f67dfb6160b2))
* **replica:** refuse by timing, cancel and lock scheduled commands ([#70](https://github.com/qvest-digital/MFDK/issues/70)) ([0a7b993](https://github.com/qvest-digital/MFDK/commit/0a7b993c19f76ce759715af6122bd9c8fbb6187d))
* **replica:** restamp or supersede a late building entry ([163b26d](https://github.com/qvest-digital/MFDK/commit/163b26dc5825a3ab46160ee1465a0763906eeb60))
* **replica:** run the leader's turn and answer commands ([6ddb5d9](https://github.com/qvest-digital/MFDK/commit/6ddb5d9ae0a8bbdd9af6e5c87f69399cbad029bf))
* **replica:** seed a class-3 replay and judge its speed ([dadfdb9](https://github.com/qvest-digital/MFDK/commit/dadfdb92e8f0b430e0e286a925316c5b37c30e02))
* **replica:** settle and restore the contact core at an install ([b9940f3](https://github.com/qvest-digital/MFDK/commit/b9940f3f827ea6f8a11a5d50885464deaae661ad))
* **replica:** snapshot every 6 MiB of log and keep 8 entries below ([8b02dc1](https://github.com/qvest-digital/MFDK/commit/8b02dc14c7c5e6e7910206795e8a4610d3ade990))
* **replica:** stamp fault Voids in a given term, expose the halt ([807413b](https://github.com/qvest-digital/MFDK/commit/807413bf0f2aee582a4b7b98070fefa618cea19b))
* **replica:** start a set at the margin its first read of inputs gives ([2f095c0](https://github.com/qvest-digital/MFDK/commit/2f095c09974a0294b807c39e8fafa55dce63266c))
* **replica:** start and step a departure from the exchange ([926e8bc](https://github.com/qvest-digital/MFDK/commit/926e8bc226213eca86f1f3371fa90fefff13841a))
* **replica:** verify bit-exact outputs per merge unit ([5b20858](https://github.com/qvest-digital/MFDK/commit/5b208586d47051e78e380d415d6c7045cc8d822d))
* **replica:** verify each voter's clock against a majority ([5b20858](https://github.com/qvest-digital/MFDK/commit/5b208586d47051e78e380d415d6c7045cc8d822d))
* **replica:** verify units, guard the clock and observe timing ([5b20858](https://github.com/qvest-digital/MFDK/commit/5b208586d47051e78e380d415d6c7045cc8d822d))
* reset a restarted group's lane at its start tick ([ba3f2ce](https://github.com/qvest-digital/MFDK/commit/ba3f2ce8e9b3dde4f7161aed1b1301374490b10a))
* **rt:** add the tick schedule, params feed and writer token ([c9796af](https://github.com/qvest-digital/MFDK/commit/c9796afabe347c447e98a8896a4cd52c9f486f25))
* **rt:** cap the depth at 2 ([f9fd86f](https://github.com/qvest-digital/MFDK/commit/f9fd86feb0f668799b021e8da5724c521c41bd6c))
* **rt:** commit pull audio from the clock thread ([0f44378](https://github.com/qvest-digital/MFDK/commit/0f44378e24603e138f1a462ecf32bc299e46f69b))
* **rt:** copy a class-3 donor's signal state on the tick thread ([25ad66a](https://github.com/qvest-digital/MFDK/commit/25ad66a70a7ba5a7a9188b313a40f67dfb6160b2))
* **rt:** copy and hand off class-3 state on the tick thread ([0ea8c01](https://github.com/qvest-digital/MFDK/commit/0ea8c0154b6da818425adf1795891d2fb58f256d))
* **rt:** deny blocking, locking and formatting calls in mfdk-rt ([d30f56c](https://github.com/qvest-digital/MFDK/commit/d30f56c89a862f365cd2500ddaac3c71b50b842a))
* **rt:** detect clock steps on the scheduler's wake ([8e847cf](https://github.com/qvest-digital/MFDK/commit/8e847cfa8d7dc5643d0599b72aa9d4e079dc7fbb))
* **rt:** end a replay attempt as a fault on a panic in process ([9cac21d](https://github.com/qvest-digital/MFDK/commit/9cac21d4f4d1cf4d12a971146d5d9ee14fbc304c))
* **rt:** fence a replica's ticks after a clock step ([7e0444c](https://github.com/qvest-digital/MFDK/commit/7e0444ccbb7bbb47a8ab0e5aaf6938643768988f))
* **rt:** fill the ticks a singleton skips after a gap ([b04ca50](https://github.com/qvest-digital/MFDK/commit/b04ca502b183dd460ab6e75aee6e70140b4e7858))
* **rt:** gate RT code on no allocation, and run it under RTSan ([d30f56c](https://github.com/qvest-digital/MFDK/commit/d30f56c89a862f365cd2500ddaac3c71b50b842a))
* **rt:** give the stop a pull lane found after its body returned ([9b59900](https://github.com/qvest-digital/MFDK/commit/9b599003a1dd03356badb36de24f8612d9b5b0fe))
* **rt:** hand a tick its inputs' state, source and constant fill ([7c1e12d](https://github.com/qvest-digital/MFDK/commit/7c1e12d32d41a062467db462cab95a1fe5fd52eb))
* **rt:** judge an input's committed flow alike on every replica ([ba917ae](https://github.com/qvest-digital/MFDK/commit/ba917ae0c52f105d5e974d920ca7c589aa6f5819))
* **rt:** lock memory once the lane is built and prefaulted ([185f660](https://github.com/qvest-digital/MFDK/commit/185f660f6960cad00da61f95751397cc446f8adf))
* **rt:** prefault a replayed state before the tick thread takes it ([d9d6a17](https://github.com/qvest-digital/MFDK/commit/d9d6a17300a2f61454699ee59a82d3dde3459f6f))
* **rt:** publish a replica's halt to its tick thread without a lock ([807413b](https://github.com/qvest-digital/MFDK/commit/807413bf0f2aee582a4b7b98070fefa618cea19b))
* **rt:** read a class-3 replay's history beside the lane ([d9d6a17](https://github.com/qvest-digital/MFDK/commit/d9d6a17300a2f61454699ee59a82d3dde3459f6f))
* **rt:** record a fault in the function's code before exit ([28a14d3](https://github.com/qvest-digital/MFDK/commit/28a14d3bf0954d50749a1991414a96baad09f559))
* **rt:** refuse a CPU below the baseline before the engine starts ([d30f56c](https://github.com/qvest-digital/MFDK/commit/d30f56c89a862f365cd2500ddaac3c71b50b842a))
* **rt:** render black fills, check frame caps, resolve geometry ([6c16345](https://github.com/qvest-digital/MFDK/commit/6c163452e83f411a208f034ed31d480825804d05))
* **rt:** replay a class-3 join off the tick thread and hand it over ([95e8e09](https://github.com/qvest-digital/MFDK/commit/95e8e09ab6241e6d048d2524bf3489978d5ba242))
* **rt:** run a clock domain's ticks on hard-rt and pull hosts ([aa9f839](https://github.com/qvest-digital/MFDK/commit/aa9f8392895f01df2fecb61f240e27ce33bdd462))
* **rt:** set up RT, the denormal mode, preflight and the RT gates ([d30f56c](https://github.com/qvest-digital/MFDK/commit/d30f56c89a862f365cd2500ddaac3c71b50b842a))
* **rt:** set up the process and its threads for RT, degrading each step ([d30f56c](https://github.com/qvest-digital/MFDK/commit/d30f56c89a862f365cd2500ddaac3c71b50b842a))
* **rt:** take over a held member flow, stop on a foreign writer ([6f7c28d](https://github.com/qvest-digital/MFDK/commit/6f7c28d85a330c20a481c7884f836c184d95f208))
* **rt:** write a singleton ahead of the clock within its ring bound ([0d0eff4](https://github.com/qvest-digital/MFDK/commit/0d0eff45ad14d5b30f2eb37e57c9926bc778b9c6))
* **runtime:** add extension hooks and devices, from Rust and C ([#82](https://github.com/qvest-digital/MFDK/issues/82)) ([da9dbed](https://github.com/qvest-digital/MFDK/commit/da9dbed060d68d17597b3426006090c799a558b1))
* **runtime:** add the roll gate subcommand ([c6c7b0b](https://github.com/qvest-digital/MFDK/commit/c6c7b0b617d19d7ccb8b49055cb82ef43bed12a3))
* **runtime:** apply committed commands on a live reducer thread ([ed2ea68](https://github.com/qvest-digital/MFDK/commit/ed2ea68d9254d93f310dc3bb628566ee63193c6d))
* **runtime:** authenticate the command API from the environment ([35ba115](https://github.com/qvest-digital/MFDK/commit/35ba115095eb36f1e90fcd7e22e535d3877facec))
* **runtime:** build a lane on the committed flows of followed inputs ([34841b8](https://github.com/qvest-digital/MFDK/commit/34841b87479249303a1fb909c284df2d82967ded))
* **runtime:** commit and apply what replicas see of their inputs ([d4210c2](https://github.com/qvest-digital/MFDK/commit/d4210c25745049225b86ef04772665e93beb50e8))
* **runtime:** depart through the gate on SIGTERM ([926e8bc](https://github.com/qvest-digital/MFDK/commit/926e8bc226213eca86f1f3371fa90fefff13841a))
* **runtime:** derive a class-3 replay's params from its commands ([5322fa9](https://github.com/qvest-digital/MFDK/commit/5322fa912793fb118ae0239564119518e75e63d8))
* **runtime:** donate a class-3 replica's core from the tick thread ([56ab91a](https://github.com/qvest-digital/MFDK/commit/56ab91a3f20b5e1f1ec0641822d5741a0861432f))
* **runtime:** export metrics and write the log as JSON lines ([6253d1d](https://github.com/qvest-digital/MFDK/commit/6253d1d3ee63236a55e906a58d6789029df2ecb2))
* **runtime:** export restart empty as a gauge, an event and alerts ([df01b69](https://github.com/qvest-digital/MFDK/commit/df01b697759259a963a27f6fc06dd45aa8abd775))
* **runtime:** halt a replica on a panic in process, without an exit ([807413b](https://github.com/qvest-digital/MFDK/commit/807413bf0f2aee582a4b7b98070fefa618cea19b))
* **runtime:** halt a restarted replica on its fault record ([3a11e14](https://github.com/qvest-digital/MFDK/commit/3a11e14067d083e7330e9abe3d02fa81b39e6115))
* **runtime:** hash each committed unit on a verifier thread ([bf00be4](https://github.com/qvest-digital/MFDK/commit/bf00be42637d663fee7cc7a52435cf5eef5ed9a7))
* **runtime:** hold a slow joiner's start series ([b9a1398](https://github.com/qvest-digital/MFDK/commit/b9a1398a1fe6d101dcc5ec12b56f443c247c0001))
* **runtime:** hold the start while a followed input is pending ([#105](https://github.com/qvest-digital/MFDK/issues/105)) ([340e264](https://github.com/qvest-digital/MFDK/commit/340e2647d139f2fcc04c588c6e20aadf2431996e))
* **runtime:** issue the peer leaf from the instance CA ([f9cf173](https://github.com/qvest-digital/MFDK/commit/f9cf17387f8ffdd4a9574a64418b5b5f1860d761))
* **runtime:** join a class-3 replica by replay on a thread of its own ([d9d6a17](https://github.com/qvest-digital/MFDK/commit/d9d6a17300a2f61454699ee59a82d3dde3459f6f))
* **runtime:** keep, retry and re-anchor a lane built late ([b130dca](https://github.com/qvest-digital/MFDK/commit/b130dcabb392589bdb0edcf42cdbf2c52b128d78))
* **runtime:** log the tick a diverged replica withholds from ([2ff1c89](https://github.com/qvest-digital/MFDK/commit/2ff1c8923a494a648e68521228dbd4b97d0cbdbc))
* **runtime:** log the withhold branch that decides a tick ([#119](https://github.com/qvest-digital/MFDK/issues/119)) ([381ac14](https://github.com/qvest-digital/MFDK/commit/381ac141c158c55b92274703776dc60025357569))
* **runtime:** log what a class-3 join waits on ([16b9b44](https://github.com/qvest-digital/MFDK/commit/16b9b44b625ac0b556f4720d4b61714e578be5b7))
* **runtime:** name a baseline and decide entries on the leader ([8b5fbd5](https://github.com/qvest-digital/MFDK/commit/8b5fbd582fb6943ab7b4e855d7ed8470a0333dd1))
* **runtime:** name each input's floor source and alert the default ([2f095c0](https://github.com/qvest-digital/MFDK/commit/2f095c09974a0294b807c39e8fafa55dce63266c))
* **runtime:** name the command API's sign-in mode in /status ([35ba115](https://github.com/qvest-digital/MFDK/commit/35ba115095eb36f1e90fcd7e22e535d3877facec))
* **runtime:** pin extension versions in the lock and the key ([58b3829](https://github.com/qvest-digital/MFDK/commit/58b38293a42e69d4dedb8b87ed7b3758377f6689))
* **runtime:** publish the timing record and bound raises by Y ([8554604](https://github.com/qvest-digital/MFDK/commit/85546047a74b9774ef511cbc0a30be52701fd803))
* **runtime:** read declared secrets and reload them every 10 s ([f9cf173](https://github.com/qvest-digital/MFDK/commit/f9cf17387f8ffdd4a9574a64418b5b5f1860d761))
* **runtime:** record a fatal signal in reduce or derive ([0e94d6d](https://github.com/qvest-digital/MFDK/commit/0e94d6d5ceb15e971d009342fe9a150b20dc9546))
* **runtime:** refuse an input whose ring history its reader outgrows ([d79b381](https://github.com/qvest-digital/MFDK/commit/d79b381a462096b1f05fc6f86614dc5bac1d7a5c))
* **runtime:** report the engine's key and watch the control threads ([609daa3](https://github.com/qvest-digital/MFDK/commit/609daa31baaf03ef34cd74a9a5e59b6c4cecf892))
* **runtime:** restart a set empty when its voters lost a majority ([df01b69](https://github.com/qvest-digital/MFDK/commit/df01b697759259a963a27f6fc06dd45aa8abd775))
* **runtime:** run a replicated lane at the set's margin in force ([c833d09](https://github.com/qvest-digital/MFDK/commit/c833d0996da5fab7598740ebb3d486b54d3745bf))
* **runtime:** run a singleton function as its pod runs it ([9b59900](https://github.com/qvest-digital/MFDK/commit/9b599003a1dd03356badb36de24f8612d9b5b0fe))
* **runtime:** run a singleton's inputs, families and RT start ([185f660](https://github.com/qvest-digital/MFDK/commit/185f660f6960cad00da61f95751397cc446f8adf))
* **runtime:** run lockstep and 2 + W engines' control plane ([464320e](https://github.com/qvest-digital/MFDK/commit/464320ea3c58827d6ecdb0decd3245a24e74dd6c))
* **runtime:** run the pod remedy on the 2 + W engine leader ([7db33a4](https://github.com/qvest-digital/MFDK/commit/7db33a4316b33dcdb8d6168a38caea2542419c86))
* **runtime:** start a replaced singleton from its bootstrap marker ([#191](https://github.com/qvest-digital/MFDK/issues/191)) ([77cac6f](https://github.com/qvest-digital/MFDK/commit/77cac6f826d5e9d321289d31d8b2b6957fe98695))
* **runtime:** take commands from the API to the leader and back ([#76](https://github.com/qvest-digital/MFDK/issues/76)) ([4318a18](https://github.com/qvest-digital/MFDK/commit/4318a1899a84f5929ad94b365fd50c478ce1ca14))
* **runtime:** take commands in a singleton through a journal ([95adb29](https://github.com/qvest-digital/MFDK/commit/95adb2927f01c34f4cdcc1a38ee182a8f7a2bb1a))
* **runtime:** time each input's arrival on an off-RT observer ([79c4034](https://github.com/qvest-digital/MFDK/commit/79c403420d6ead961b3212ed4120ca6a1d6ba8ca))
* **time:** add sliding p99.99 windows and clock step detection ([5b20858](https://github.com/qvest-digital/MFDK/commit/5b208586d47051e78e380d415d6c7045cc8d822d))
* **timecode:** write ahead of the clock when configured ([#160](https://github.com/qvest-digital/MFDK/issues/160)) ([92e8768](https://github.com/qvest-digital/MFDK/commit/92e87686d2928f8aeb203baee100a495e0a48a31))
* **time:** compose index math from libmxl and check the TAI clock ([a914077](https://github.com/qvest-digital/MFDK/commit/a91407761ab3c4be170dc117c0e49fc5ff3caa49))
* **witness:** add the mfdk-witness static binary ([b0221ab](https://github.com/qvest-digital/MFDK/commit/b0221ab73f54d530ee3bd9487de6ab0fb5472f0b))
* **witness:** depart on SIGTERM ([926e8bc](https://github.com/qvest-digital/MFDK/commit/926e8bc226213eca86f1f3371fa90fefff13841a))


### Bug Fixes

* **api:** leave room for a stream command's members in its cap ([ace40d1](https://github.com/qvest-digital/MFDK/commit/ace40d1543e1a990c562233bb18483b29ef154f3))
* **api:** serve a cookie stream only to the function's own origin ([ace40d1](https://github.com/qvest-digital/MFDK/commit/ace40d1543e1a990c562233bb18483b29ef154f3))
* **chart:** give the witness its own list form, identity and probes ([c6c7b0b](https://github.com/qvest-digital/MFDK/commit/c6c7b0b617d19d7ccb8b49055cb82ef43bed12a3))
* **chart:** hold a roll whose unavailable engines would take a majority ([#188](https://github.com/qvest-digital/MFDK/issues/188)) ([985993c](https://github.com/qvest-digital/MFDK/commit/985993ce6609d66d5c4126152b535e1491af6058))
* **chart:** keep the bootstrap marker to the engines ([c6c7b0b](https://github.com/qvest-digital/MFDK/commit/c6c7b0b617d19d7ccb8b49055cb82ef43bed12a3))
* **chart:** request a singleton's disk store as ephemeral storage ([#143](https://github.com/qvest-digital/MFDK/issues/143)) ([c37561d](https://github.com/qvest-digital/MFDK/commit/c37561d4beee5a2c6c5a90a13ddeea2457a0b0ee))
* **chart:** size rings and the skew budget over the allowed rates ([f7b35d7](https://github.com/qvest-digital/MFDK/commit/f7b35d75e511a3d9ffce00aa37b42809b78c86cf))
* **cli:** name the scaffold's images by the MFDK version ([49093c8](https://github.com/qvest-digital/MFDK/commit/49093c83bfe526cc7371a90e03b47c379c81b914))
* **cli:** recheck breaking changes on pull request edits ([34f944a](https://github.com/qvest-digital/MFDK/commit/34f944aeb960b744601cfecab0097b18b35d1ecf))
* **c:** run the roll gate from a C function's binary ([c6c7b0b](https://github.com/qvest-digital/MFDK/commit/c6c7b0b617d19d7ccb8b49055cb82ef43bed12a3))
* **describe:** bound a blocking commit's next tick by tau - w ([a1f46cd](https://github.com/qvest-digital/MFDK/commit/a1f46cd8f93ac2d37ff65aace98958035ef0e432))
* **describe:** bound a donor's copy by its tick's latest settle ([0ea8c01](https://github.com/qvest-digital/MFDK/commit/0ea8c0154b6da818425adf1795891d2fb58f256d))
* **describe:** give a donor's copy without outputs the video slack ([56ab91a](https://github.com/qvest-digital/MFDK/commit/56ab91a3f20b5e1f1ec0641822d5741a0861432f))
* **describe:** keep the schema's reserved names equal to describe's ([c6c7b0b](https://github.com/qvest-digital/MFDK/commit/c6c7b0b617d19d7ccb8b49055cb82ef43bed12a3))
* **describe:** make the default state bound a u64 the codec leaves alone ([23e3874](https://github.com/qvest-digital/MFDK/commit/23e387442b59888a4d3b264626bdf78ef36f4bc8))
* **describe:** name the missing range when a count parameter has none ([a1f46cd](https://github.com/qvest-digital/MFDK/commit/a1f46cd8f93ac2d37ff65aace98958035ef0e432))
* **describe:** parse JSON numbers with float_roundtrip in every build ([23e3874](https://github.com/qvest-digital/MFDK/commit/23e387442b59888a4d3b264626bdf78ef36f4bc8))
* **describe:** refuse an invalid type in encode and decode ([23e3874](https://github.com/qvest-digital/MFDK/commit/23e387442b59888a4d3b264626bdf78ef36f4bc8))
* **describe:** refuse integer tokens beyond 64 bits when reading JSON ([e5a732f](https://github.com/qvest-digital/MFDK/commit/e5a732ff26313356124348631c4fb72fe2eb917e))
* **describe:** reserve auth and audit as function names ([35ba115](https://github.com/qvest-digital/MFDK/commit/35ba115095eb36f1e90fcd7e22e535d3877facec))
* **describe:** state that integer schemas admit integral floats ([23e3874](https://github.com/qvest-digital/MFDK/commit/23e387442b59888a4d3b264626bdf78ef36f4bc8))
* **describe:** take IS-04's resource id pattern for flow and source ids ([23e3874](https://github.com/qvest-digital/MFDK/commit/23e387442b59888a4d3b264626bdf78ef36f4bc8))
* **golden:** keep perturbed grains off the plain run's addresses ([5df10fb](https://github.com/qvest-digital/MFDK/commit/5df10fbbd0fc9fed7687dc9ab541fcb212a037b8))
* **golden:** move the function's own state on each perturbed tick ([#75](https://github.com/qvest-digital/MFDK/issues/75)) ([a317119](https://github.com/qvest-digital/MFDK/commit/a317119a4cc09395c8c205055d234a9e83165b8a))
* **golden:** reject conflicting native rows from the same source ([#203](https://github.com/qvest-digital/MFDK/issues/203)) ([c33a089](https://github.com/qvest-digital/MFDK/commit/c33a0890cfe2afab1a264c7b3236264a2496928d))
* **images:** rebuild local crates over a shared build cache ([114cb61](https://github.com/qvest-digital/MFDK/commit/114cb61378eca5a5dcd5b60b3da16dbf923761e3))
* **images:** refuse a builder of both arches without both runtimes ([#126](https://github.com/qvest-digital/MFDK/issues/126)) ([5eabe5a](https://github.com/qvest-digital/MFDK/commit/5eabe5a0442c6abe6666dfc72e324112f4dd3b8b))
* **macros:** build a state's vocabulary type once ([#167](https://github.com/qvest-digital/MFDK/issues/167)) ([927ff18](https://github.com/qvest-digital/MFDK/commit/927ff189d025a76112587df4a85c96de5837668c))
* **macros:** read the manifest directory when the test runs ([#185](https://github.com/qvest-digital/MFDK/issues/185)) ([a24b5a4](https://github.com/qvest-digital/MFDK/commit/a24b5a453cfd226b0da4951f7015ac78608093af))
* **obs:** count a replica that is no voter as absent at the gate ([c6c7b0b](https://github.com/qvest-digital/MFDK/commit/c6c7b0b617d19d7ccb8b49055cb82ef43bed12a3))
* **obs:** count the voters a page names in the gate's majority ([#90](https://github.com/qvest-digital/MFDK/issues/90)) ([2dc946c](https://github.com/qvest-digital/MFDK/commit/2dc946c1b3fed6b3ecdba6e3cb90ee0e69882c7e))
* **obs:** refuse a roll that leaves the voters no majority ([c6c7b0b](https://github.com/qvest-digital/MFDK/commit/c6c7b0b617d19d7ccb8b49055cb82ef43bed12a3))
* **offline:** reuse domain names across harness runs ([b2caea6](https://github.com/qvest-digital/MFDK/commit/b2caea654e5f944a6e98d4049bcc393d5b0d9dc1))
* **replica:** await a unit before the voter records its own hash ([bf00be4](https://github.com/qvest-digital/MFDK/commit/bf00be42637d663fee7cc7a52435cf5eef5ed9a7))
* **replica:** back off before redialing a peer that refused this voter ([0228f88](https://github.com/qvest-digital/MFDK/commit/0228f880d5f407c5800d5ec1b350a6ad4bfff394))
* **replica:** bound every hand-over silence ([2ff1c89](https://github.com/qvest-digital/MFDK/commit/2ff1c8923a494a648e68521228dbd4b97d0cbdbc))
* **replica:** count a report by its own connection's Hello ([#135](https://github.com/qvest-digital/MFDK/issues/135)) ([8ccb81f](https://github.com/qvest-digital/MFDK/commit/8ccb81fda156849bd97277be524ea62809a7bea4))
* **replica:** count a resync's rejoin in the restart record ([7258eec](https://github.com/qvest-digital/MFDK/commit/7258eeceb82223bb8dac9699b8272a60b124706e))
* **replica:** count only current voters toward initial readiness ([2f095c0](https://github.com/qvest-digital/MFDK/commit/2f095c09974a0294b807c39e8fafa55dce63266c))
* **replica:** decide again an entry whose decision was not written ([#148](https://github.com/qvest-digital/MFDK/issues/148)) ([fc3415b](https://github.com/qvest-digital/MFDK/commit/fc3415b43dda01ab3c5b02aead2f2a796fe8589e))
* **replica:** diverge an engine only against a majority ([2ff1c89](https://github.com/qvest-digital/MFDK/commit/2ff1c8923a494a648e68521228dbd4b97d0cbdbc))
* **replica:** end a divergence when a snapshot is installed ([b04ca50](https://github.com/qvest-digital/MFDK/commit/b04ca502b183dd460ab6e75aee6e70140b4e7858))
* **replica:** end a hand-over by silence after six election timeouts ([0cf1a1a](https://github.com/qvest-digital/MFDK/commit/0cf1a1a88acf3562ea57b6fb3f46e6199de9e763))
* **replica:** form a fresh group when every engine restarts empty ([ac508ef](https://github.com/qvest-digital/MFDK/commit/ac508ef1fac5d553cb6dbe65c34a810d6c16c71d))
* **replica:** free the contact slot of a replaced peer ([b9940f3](https://github.com/qvest-digital/MFDK/commit/b9940f3f827ea6f8a11a5d50885464deaae661ad))
* **replica:** hand the lead to no diverged engine ([2ff1c89](https://github.com/qvest-digital/MFDK/commit/2ff1c8923a494a648e68521228dbd4b97d0cbdbc))
* **replica:** hold a timing change by its earlier deadline ([a8e725b](https://github.com/qvest-digital/MFDK/commit/a8e725b408ac4d40d3597766a93c3ec31643c985))
* **replica:** hold commands from a restart until an engine is built ([03e6492](https://github.com/qvest-digital/MFDK/commit/03e6492742a4c54a761b4cd8b725adbd7b31d0de))
* **replica:** keep a shadow bound for every output ([8e847cf](https://github.com/qvest-digital/MFDK/commit/8e847cfa8d7dc5643d0599b72aa9d4e079dc7fbb))
* **replica:** keep fresh engines fresh after a majority loss ([515612a](https://github.com/qvest-digital/MFDK/commit/515612a22e6e00fb310d39b36891cf44f6571f4c))
* **replica:** keep the oldest awaited units of a voter in shadow ([#187](https://github.com/qvest-digital/MFDK/issues/187)) ([5e8f303](https://github.com/qvest-digital/MFDK/commit/5e8f303d56fe16c70af5acedd35a1ac2627ac183))
* **replica:** keep the shadow bound per output ([609daa3](https://github.com/qvest-digital/MFDK/commit/609daa31baaf03ef34cd74a9a5e59b6c4cecf892))
* **replica:** learn no listed entry at or below the own commit index ([8b02dc1](https://github.com/qvest-digital/MFDK/commit/8b02dc14c7c5e6e7910206795e8a4610d3ade990))
* **replica:** name a stalled sole baseline again while nobody commits ([#125](https://github.com/qvest-digital/MFDK/issues/125)) ([83a47e9](https://github.com/qvest-digital/MFDK/commit/83a47e97e8ff1eed2e622689f3ac3d39a70d5300))
* **replica:** pass a lost baseline only to an engine that agreed ([2ff1c89](https://github.com/qvest-digital/MFDK/commit/2ff1c8923a494a648e68521228dbd4b97d0cbdbc))
* **replica:** propose no timing entry the log already holds ([#172](https://github.com/qvest-digital/MFDK/issues/172)) ([5197aa2](https://github.com/qvest-digital/MFDK/commit/5197aa27c251a4d6c5a352c3e72383de052730cf))
* **replica:** put a joiner in shadow when it takes the set's state ([#159](https://github.com/qvest-digital/MFDK/issues/159)) ([5acf86c](https://github.com/qvest-digital/MFDK/commit/5acf86c676c98f35428e43b6818293073188596f))
* **replica:** rank an unverified incarnation after verified ones ([2ff1c89](https://github.com/qvest-digital/MFDK/commit/2ff1c8923a494a648e68521228dbd4b97d0cbdbc))
* **replica:** read the inputs in a Restart that finds no marker ([2f095c0](https://github.com/qvest-digital/MFDK/commit/2f095c09974a0294b807c39e8fafa55dce63266c))
* **replica:** refuse a joiner of another config hash with exit 78 ([#156](https://github.com/qvest-digital/MFDK/issues/156)) ([d3d58be](https://github.com/qvest-digital/MFDK/commit/d3d58beefff7acdd0b77ad50f1865b02a02d6ba7))
* **replica:** remove a voter whose unknown departure was a scale-in ([0cf1a1a](https://github.com/qvest-digital/MFDK/commit/0cf1a1a88acf3562ea57b6fb3f46e6199de9e763))
* **replica:** resume a shadow replica once its unit is reported ([57da4b7](https://github.com/qvest-digital/MFDK/commit/57da4b7b64db1f4a78dcafb5f7f88c6e4bc31591))
* **replica:** resync a diverged engine through the departure gate ([2ff1c89](https://github.com/qvest-digital/MFDK/commit/2ff1c8923a494a648e68521228dbd4b97d0cbdbc))
* **replica:** resync beside a withdrawn engine, not during a roll ([0cf1a1a](https://github.com/qvest-digital/MFDK/commit/0cf1a1a88acf3562ea57b6fb3f46e6199de9e763))
* **replica:** stop slow dials and late answers cutting peers off ([#65](https://github.com/qvest-digital/MFDK/issues/65)) ([f203b34](https://github.com/qvest-digital/MFDK/commit/f203b34a0f79a80816e26d22eaeba2ee3853a19d))
* **replica:** take nothing in a resumed fault's hold before its A_v ([3a11e14](https://github.com/qvest-digital/MFDK/commit/3a11e14067d083e7330e9abe3d02fa81b39e6115))
* **replica:** turn ready only with a majority of the configured voters ([#129](https://github.com/qvest-digital/MFDK/issues/129)) ([31b48b6](https://github.com/qvest-digital/MFDK/commit/31b48b633828a13eb09de9742a051b8b4ad14962))
* **replica:** wait for a committed index before deciding it ([#196](https://github.com/qvest-digital/MFDK/issues/196)) ([e7b7433](https://github.com/qvest-digital/MFDK/commit/e7b74335936eafe2fa444bede0eb3a4c71be0d06))
* **rt:** give the catch-up budget a 10 ms floor ([#88](https://github.com/qvest-digital/MFDK/issues/88)) ([20f2c68](https://github.com/qvest-digital/MFDK/commit/20f2c685b1607403ccb5188e6b2acabd7b863beb))
* **rt:** give the fault handler room on the alternate signal stack ([9cac21d](https://github.com/qvest-digital/MFDK/commit/9cac21d4f4d1cf4d12a971146d5d9ee14fbc304c))
* **rt:** hand a never-run pull audio tick to the clock thread ([8e847cf](https://github.com/qvest-digital/MFDK/commit/8e847cfa8d7dc5643d0599b72aa9d4e079dc7fbb))
* **rt:** hold one discrete tick on the hard-rt thread ([#152](https://github.com/qvest-digital/MFDK/issues/152)) ([355be69](https://github.com/qvest-digital/MFDK/commit/355be699fcc781c3b3ab5a99acb1edfea68414d9))
* **rt:** keep a call's fault and pass other threads' signals on ([9cac21d](https://github.com/qvest-digital/MFDK/commit/9cac21d4f4d1cf4d12a971146d5d9ee14fbc304c))
* **rt:** keep another process's signal out of the fault record ([#55](https://github.com/qvest-digital/MFDK/issues/55)) ([a11bf95](https://github.com/qvest-digital/MFDK/commit/a11bf953f75822550c6647035b4e08461ae0cf59))
* **rt:** leave a tick the commands halt unprocessed in a replay ([d9d6a17](https://github.com/qvest-digital/MFDK/commit/d9d6a17300a2f61454699ee59a82d3dde3459f6f))
* **rt:** leave the fault signals unblocked on set-up threads ([9b59900](https://github.com/qvest-digital/MFDK/commit/9b599003a1dd03356badb36de24f8612d9b5b0fe))
* **rt:** name the offer a stopped replay leaves with the tick thread ([b2f919d](https://github.com/qvest-digital/MFDK/commit/b2f919d1023152a00896e212bbfd452c1836d6c0))
* **rt:** report withheld pull audio ticks behind their writes ([609daa3](https://github.com/qvest-digital/MFDK/commit/609daa31baaf03ef34cd74a9a5e59b6c4cecf892))
* **rt:** take a panic on the replay as the tick thread takes it ([d9d6a17](https://github.com/qvest-digital/MFDK/commit/d9d6a17300a2f61454699ee59a82d3dde3459f6f))
* **runtime:** bound the writes a leader's turn waits on ([3fea160](https://github.com/qvest-digital/MFDK/commit/3fea1607079bdb0882b6c266dae7b8f7dc6df9b4))
* **runtime:** complete a joint configuration its leader left ([3fea160](https://github.com/qvest-digital/MFDK/commit/3fea1607079bdb0882b6c266dae7b8f7dc6df9b4))
* **runtime:** construct the state before choosing the start tick ([#165](https://github.com/qvest-digital/MFDK/issues/165)) ([7cdaa73](https://github.com/qvest-digital/MFDK/commit/7cdaa73fe4965b29819346b66dc46c20593dd1df))
* **runtime:** copy no donor state from a tick the catch halted ([d9d6a17](https://github.com/qvest-digital/MFDK/commit/d9d6a17300a2f61454699ee59a82d3dde3459f6f))
* **runtime:** count the hold cap's margin from the input specs ([3a11e14](https://github.com/qvest-digital/MFDK/commit/3a11e14067d083e7330e9abe3d02fa81b39e6115))
* **runtime:** decide every due tick in a fence turn ([#68](https://github.com/qvest-digital/MFDK/issues/68)) ([4142708](https://github.com/qvest-digital/MFDK/commit/4142708097d21e28392dd14249759744dd9046dd))
* **runtime:** end a joiner's divergence when it takes the set's state ([d9d6a17](https://github.com/qvest-digital/MFDK/commit/d9d6a17300a2f61454699ee59a82d3dde3459f6f))
* **runtime:** end a reset replica's divergence at its start tick ([515612a](https://github.com/qvest-digital/MFDK/commit/515612a22e6e00fb310d39b36891cf44f6571f4c))
* **runtime:** exit with the lane's reason once the lane stopped ([56ab91a](https://github.com/qvest-digital/MFDK/commit/56ab91a3f20b5e1f1ec0641822d5741a0861432f))
* **runtime:** hand a lane over on the record its start came from ([22369bf](https://github.com/qvest-digital/MFDK/commit/22369bfc37c76c1579d155bab4a7ba5c30d01939))
* **runtime:** honor committed inputs during replay ([770a5c3](https://github.com/qvest-digital/MFDK/commit/770a5c39adc52bf393227097a10753dc7e5ba493))
* **runtime:** keep a margin raise whose report the ring dropped ([6253d1d](https://github.com/qvest-digital/MFDK/commit/6253d1d3ee63236a55e906a58d6789029df2ecb2))
* **runtime:** leave restart_wait once the set adds slot 0 ([16b9b44](https://github.com/qvest-digital/MFDK/commit/16b9b44b625ac0b556f4720d4b61714e578be5b7))
* **runtime:** publish readiness before logging it ([#99](https://github.com/qvest-digital/MFDK/issues/99)) ([c1241ba](https://github.com/qvest-digital/MFDK/commit/c1241ba8683bf6d23ed9331112dfa9037e16a9ad))
* **runtime:** record crashes on the pull and replay threads ([b9a1398](https://github.com/qvest-digital/MFDK/commit/b9a1398a1fe6d101dcc5ec12b56f443c247c0001))
* **runtime:** resume a replica in shadow on the units it computed ([e95243e](https://github.com/qvest-digital/MFDK/commit/e95243e36d0b3c443cc95cd8345a8b0cc133d7e1))
* **runtime:** resume a withdrawn voter with no output hashed ([16b9b44](https://github.com/qvest-digital/MFDK/commit/16b9b44b625ac0b556f4720d4b61714e578be5b7))
* **runtime:** start a restart past the booked write-ahead ([03e6492](https://github.com/qvest-digital/MFDK/commit/03e6492742a4c54a761b4cd8b725adbd7b31d0de))
* **runtime:** start a set only once slot 0 heard every slot ([#181](https://github.com/qvest-digital/MFDK/issues/181)) ([0bccb70](https://github.com/qvest-digital/MFDK/commit/0bccb70af9da247dfef7bdfd4256c4371b252cc1))
* **runtime:** start a taken-over flow past the other writer's head ([#169](https://github.com/qvest-digital/MFDK/issues/169)) ([3df7c55](https://github.com/qvest-digital/MFDK/commit/3df7c55cf9b3103f0f95d227b3aaa2f62db5955e))
* **verifier:** fingerprint applied commands on committed and shadow units ([770a5c3](https://github.com/qvest-digital/MFDK/commit/770a5c39adc52bf393227097a10753dc7e5ba493))


### Code Refactoring

* **replica:** share the voter TLS, incarnation and stop rule ([464320e](https://github.com/qvest-digital/MFDK/commit/464320ea3c58827d6ecdb0decd3245a24e74dd6c))
* share tick assembly and isolate voter report preparation ([b2caea6](https://github.com/qvest-digital/MFDK/commit/b2caea654e5f944a6e98d4049bcc393d5b0d9dc1))


### Build System

* **chart:** raise protobuf in the readiness tests to 1.36.7 ([#15](https://github.com/qvest-digital/MFDK/issues/15)) ([d65302c](https://github.com/qvest-digital/MFDK/commit/d65302c7d44b59bc1cb3d104fcd0bd0e1b3cb776))
* pin the Rust toolchain to 1.100.1 ([23e3874](https://github.com/qvest-digital/MFDK/commit/23e387442b59888a4d3b264626bdf78ef36f4bc8))


### Continuous Integration

* check that every crate takes the workspace version ([de9da5f](https://github.com/qvest-digital/MFDK/commit/de9da5fbe0a50b7284eb28c59a1b09318c1ff28e))
* compare the C ABI layout with the merge ref's base ([#161](https://github.com/qvest-digital/MFDK/issues/161)) ([cd6b55b](https://github.com/qvest-digital/MFDK/commit/cd6b55b93cc4acbbc8873363a00a78de6eadfba3))
* fail the rust job on rustdoc warnings and fix its doc links ([ed9e492](https://github.com/qvest-digital/MFDK/commit/ed9e49295d23a9a1f9e37896e1c8fb6c28245ab7))
* give Dependabot security updates conventional titles ([de9da5f](https://github.com/qvest-digital/MFDK/commit/de9da5fbe0a50b7284eb28c59a1b09318c1ff28e))
* **release:** pin the signer revision for function attestations ([#202](https://github.com/qvest-digital/MFDK/issues/202)) ([f8fde85](https://github.com/qvest-digital/MFDK/commit/f8fde85a4600b34bfb3365550d298bdf501b08c6))
* **release:** publish the images and library chart at release tags ([49093c8](https://github.com/qvest-digital/MFDK/commit/49093c83bfe526cc7371a90e03b47c379c81b914))
* run the mfdk-time tests at a kernel TAI offset ([a914077](https://github.com/qvest-digital/MFDK/commit/a91407761ab3c4be170dc117c0e49fc5ff3caa49))


### Miscellaneous

* bootstrap the repository ([#1](https://github.com/qvest-digital/MFDK/issues/1)) ([096e174](https://github.com/qvest-digital/MFDK/commit/096e174e95368090390929b55d32210d6e920d89))
* give lint allows reasons and share block_signals ([ed9e492](https://github.com/qvest-digital/MFDK/commit/ed9e49295d23a9a1f9e37896e1c8fb6c28245ab7))

---
This PR was generated with [Release Please](https://github.com/googleapis/release-please). See [documentation](https://github.com/googleapis/release-please#release-please).