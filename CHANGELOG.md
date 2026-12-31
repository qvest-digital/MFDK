# Changelog

## [0.1.0-rc.1](https://github.com/qvest-digital/MFDK/releases/tag/v0.1.0-rc.1) (2026-12-31)

The first release candidate of the MFDK, a Rust library with a C interface for writing media functions on Media eXchange Layer (MXL) flows.

### Features

* A function declares its inputs, outputs, parameters and commands, and computes one tick at a time. The runtime reads and writes the video, audio and data flows and applies each command at a set tick.
* The same function runs as one process or as a set of replicas that write the same output.
* The runtime serves the HTTP API, sign-in, NMOS and metrics from the declaration, and the files of a web UI that the function brings.
* `mfdk new` scaffolds a function, `mfdk check` and `mfdk bless` verify it and its recorded results, and `mfdk skills sync` installs instructions for coding agents.
* Signed runtime, witness and builder images for amd64 and arm64, a Helm library chart and a bill of materials.

[Install](https://github.com/qvest-digital/MFDK/blob/v0.1.0-rc.1/docs/guides/install.md) starts a function on this release. [Known limits](https://github.com/qvest-digital/MFDK/blob/v0.1.0-rc.1/docs/concepts/limits.md) says which updates keep the output of a running set and which faults interrupt it.
