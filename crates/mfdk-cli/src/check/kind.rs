//! Run the native function through the same scratch cluster as the kit.
use super::*;

// Share descriptor rules without linking the cluster client into the CLI.
#[path = "../../../mfdk-kind/src/selection.rs"]
mod selection;
use selection::CASES as IDS;

// renovate: datasource=docker depName=kindest/node
const NODE: &str =
    "kindest/node:v1.37.0@sha256:a1ed56cfb0e7b93589bdf97c8cd566405a265939e3620fc4f5de89adff580ae5";
pub(super) fn check(
    function: &Function,
    options: &Options,
    built: bool,
    triples: &[&str],
    report: &mut Report,
) {
    let host = Platform::host().triple;
    let skip =
        |reason, remedy| Outcome::new(Step::Kind, None, Status::Skip, reason).saw("", remedy);
    if !options.kind {
        report.push(skip("not_requested", "run mfdk check --kind"));
    } else if !built {
        report.push(skip("build", "build the host triple first"));
    } else {
        for triple in triples.iter().filter(|t| **t != host) {
            report.push(Outcome::new(Step::Kind, Some(IDS[0]), Status::Skip, "ci").on(triple));
        }
        match run(function, options) {
            Ok(rows) => report.outcomes.extend(rows.into_iter().map(|r| r.on(host))),
            Err(message) => {
                report.push(Outcome::new(Step::Kind, None, Status::Error, &message).on(host))
            }
        }
    }
}

fn image<'a>(
    dockerfile: &'a str,
    name: &str,
    flag: Option<&'a str>,
) -> Result<(&'a str, &'static str), String> {
    if let Some(value) = flag {
        return Ok((value, "flag"));
    }
    let prefix = format!("ARG {name}=");
    dockerfile
        .lines()
        .find_map(|line| line.trim().strip_prefix(&prefix))
        .filter(|value| !value.is_empty())
        .map(|value| (value, "dockerfile"))
        .ok_or_else(|| {
            format!(
                "Dockerfile has no ARG {name}, pass --{}",
                name.to_lowercase()
            )
        })
}

fn run(f: &Function, options: &Options) -> Result<Vec<Outcome>, String> {
    let dockerfile =
        fs::read_to_string(f.dir.join("Dockerfile")).map_err(|e| format!("Dockerfile: {e}"))?;
    let (builder, b) = image(&dockerfile, "BUILDER", options.builder.as_deref())?;
    let (runtime, r) = image(&dockerfile, "RUNTIME", options.runtime.as_deref())?;
    let pins = format!("builder {builder} ({b}), runtime {runtime} ({r})");
    let docker = || Command::new("docker");
    let daemon = output(docker().args(["info", "--format", "{{.ServerVersion}}"]))?;
    if !daemon.status.success() {
        return Err(format!("docker info: {}", tail(&daemon.stderr)));
    }
    for (flag, reference) in [("--builder", builder), ("--runtime", runtime)] {
        if !output(docker().args(["image", "inspect", reference]))?
            .status
            .success()
            && !output(docker().args(["pull", reference]))?.status.success()
        {
            return Ok(vec![
                Outcome::new(Step::Kind, None, Status::Skip, "no_image").saw(
                    "local or pullable images",
                    &format!("{pins}: cannot pull {reference}, set {flag}"),
                ),
            ]);
        }
    }
    let library =
        std::env::var_os("MFDK_LIBRARY").ok_or("set MFDK_LIBRARY to the mfdk-chart directory")?;
    let out = f.target.join("mfdk/check/kind");
    fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let _lock = lock(&out)?;
    let file = out.join("report.json");
    if file.exists() {
        fs::remove_file(&file).map_err(|e| e.to_string())?;
    }
    let descriptor = f.dir.join("mfdk.descriptor.json");
    let bytes = fs::read(&descriptor).map_err(|e| e.to_string())?;
    let profile: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let witness = format!(
        "ghcr.io/qvest-digital/mfdk-witness:{}",
        env!("CARGO_PKG_VERSION")
    );
    let local_witness = profile["components"][0]["profile"]["witness"] == true
        && output(docker().args(["image", "inspect", &witness]))?
            .status
            .success();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let tag = format!("mfdk-check-{}:{nonce}", f.package.to_ascii_lowercase());
    let build = output(
        docker()
            .args([
                "build",
                "--build-arg",
                &format!("BUILDER={builder}"),
                "--build-arg",
                &format!("RUNTIME={runtime}"),
                "--tag",
                &tag,
            ])
            .arg(&f.dir),
    )?;
    if !build.status.success() {
        return Err(format!("docker build ({pins}): {}", tail(&build.stderr)));
    }
    let mut runner = Command::new("mfdk-kind");
    runner
        .arg("--function")
        .arg("--checkout")
        .arg(&f.dir)
        .arg("--descriptor")
        .arg(descriptor)
        .arg("--library")
        .arg(library)
        .args(["--node-image", NODE, "--image", &tag, "--load", &tag]);
    if local_witness {
        runner.args(["--load", &witness]);
    }
    let run = output(runner.arg("--out").arg(&out));
    let mut rows = read_report(run, &file, &profile, &pins)
        .unwrap_or_else(|message| vec![Outcome::new(Step::Kind, None, Status::Error, &message)]);
    let cleanup = output(docker().args(["image", "rm", &tag])).and_then(|out| {
        if out.status.success() {
            Ok(())
        } else {
            Err(format!("{}: {}", out.status, tail(&out.stderr)))
        }
    });
    if let Err(why) = cleanup {
        let message = format!("docker image rm {tag}: {why}");
        rows.push(
            Outcome::new(Step::Kind, None, Status::Error, &message)
                .saw("local image removed", &message),
        );
    }
    Ok(rows)
}

fn read_report(
    run: Result<Output, String>,
    file: &Path,
    profile: &Value,
    pins: &str,
) -> Result<Vec<Outcome>, String> {
    let run = run?;
    let data =
        fs::read(file).map_err(|e| format!("mfdk-kind report: {e}: {}", tail(&run.stderr)))?;
    let mut rows = decode(
        &serde_json::from_slice(&data).map_err(|e| e.to_string())?,
        run.status.code(),
        profile,
    )?;
    rows[0].observed.push_str(&format!("\n{pins}"));
    Ok(rows)
}

fn lock(out: &Path) -> Result<fs::File, String> {
    let lock = fs::File::create(out.join("run.lock")).map_err(|e| e.to_string())?;
    lock.try_lock().map_err(|e| format!("kind run lock: {e}"))?;
    Ok(lock)
}

fn decode(report: &Value, exit: Option<i32>, descriptor: &Value) -> Result<Vec<Outcome>, String> {
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    let mut code = 0;
    for item in report["results"].as_array().ok_or("missing kind results")? {
        let id = IDS
            .into_iter()
            .find(|id| item["id"] == *id)
            .ok_or("unknown kind case")?;
        if !seen.insert(id) {
            return Err(format!("duplicate kind case {id}"));
        }
        let status = match item["status"].as_str() {
            Some("pass") => Status::Pass,
            Some("fail") => {
                code = code.max(1);
                Status::Fail
            }
            Some("error") => {
                code = 2;
                Status::Error
            }
            _ => return Err(format!("invalid kind status for {id}")),
        };
        let field = |key: &str| {
            item[key]
                .as_str()
                .ok_or_else(|| format!("{id}: missing {key}"))
        };
        let mut row = Outcome::new(Step::Kind, Some(id), status, field("reason")?)
            .saw(field("expected")?, field("observed")?);
        row.evidence =
            serde_json::from_value(item["evidence"].clone()).map_err(|e| format!("{id}: {e}"))?;
        rows.push(row);
    }
    for id in IDS {
        if seen.contains(id) != selection::eligible(descriptor, id) {
            return Err(format!(
                "mfdk-kind report does not match the descriptor for {id}"
            ));
        }
    }
    if exit != Some(code) || rows.first().and_then(|row| row.id) != Some(IDS[0]) {
        return Err(format!(
            "incomplete or inconsistent mfdk-kind report (exit {exit:?})"
        ));
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_requested_step_uses_image_flags() {
        let options =
            |args: &[&str]| Options::parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(!options(&[]).unwrap().kind);
        assert!(options(&["--kind"]).unwrap().kind);
        assert!(options(&["--require", "kind"]).unwrap().kind);
        assert!(options(&["--runtime", "run:1"]).is_err());
    }

    #[test]
    fn overrides_replace_only_the_named_pin() {
        let file = "ARG BUILDER=build:1\nARG RUNTIME=run:2";
        assert_eq!(
            image(file, "BUILDER", Some("new:3")).unwrap(),
            ("new:3", "flag")
        );
        assert_eq!(
            image(file, "RUNTIME", None).unwrap(),
            ("run:2", "dockerfile")
        );
        assert!(image("", "RUNTIME", None).is_err());
    }

    #[test]
    fn a_successful_process_needs_complete_consistent_results() {
        let singleton = json!({"components":[{"profile":{"values":["singleton"]}}]});
        let replicated =
            json!({"components":[{"profile":{"values":["singleton","lockstep"],"witness":true}}]});
        let mut data = json!({"results":[]});
        for id in &IDS[..3] {
            assert!(decode(&data, Some(0), &singleton).is_err());
            data["results"].as_array_mut().unwrap().push(json!({"id":id,"status":"pass","reason":"","observed":"","expected":"","evidence":[]}));
        }
        assert!(decode(&data, Some(0), &singleton).is_ok());
        assert!(decode(&data, Some(1), &singleton).is_err());
        assert!(
            decode(&data, Some(0), &replicated)
                .unwrap_err()
                .contains("RED-001")
        );
        for id in &IDS[3..5] {
            let mut item = data["results"][0].clone();
            item["id"] = json!(id);
            data["results"].as_array_mut().unwrap().push(item);
        }
        assert!(decode(&data, Some(0), &replicated).is_ok());
        assert!(decode(&data, Some(0), &singleton).is_err());
        data["results"][0]["evidence"] = json!(false);
        assert!(decode(&data, Some(0), &replicated).is_err());
    }
}
