# Changelog

## [0.1.0-rc.7](https://github.com/qvest-digital/MFDK/compare/v0.1.0-rc.6...v0.1.0-rc.7) (2027-01-02)


### Features

* **cli:** name a soak above computeUs in the check's summary ([fa088b4](https://github.com/qvest-digital/MFDK/commit/fa088b4cd4195cc5424fb7818a927190abc81ff0))


### Bug Fixes

* **examples:** read whole video grains without falling behind ([#309](https://github.com/qvest-digital/MFDK/issues/309)) ([95c4d33](https://github.com/qvest-digital/MFDK/commit/95c4d33df0f518569327128776a1b7e2110eb8f5))
* **skills:** follow the new release's upgrade steps ([fa088b4](https://github.com/qvest-digital/MFDK/commit/fa088b4cd4195cc5424fb7818a927190abc81ff0))


### Continuous Integration

* start the short jobs after the images job ([#307](https://github.com/qvest-digital/MFDK/issues/307)) ([1fc09ef](https://github.com/qvest-digital/MFDK/commit/1fc09ef2798233f0c76813d52f8cc08083250889))

## [0.1.0-rc.6](https://github.com/qvest-digital/MFDK/compare/v0.1.0-rc.5...v0.1.0-rc.6) (2027-01-02)


### Features

* **cli:** name each step of a check as it starts ([4194684](https://github.com/qvest-digital/MFDK/commit/4194684585a62e18ce68de64faa810bdb3f4f290))


### Bug Fixes

* **cli:** print no cargo errors for the scaffold's templates ([4194684](https://github.com/qvest-digital/MFDK/commit/4194684585a62e18ce68de64faa810bdb3f4f290))
* **cli:** say what to do about the libm pin and a slow soak ([4194684](https://github.com/qvest-digital/MFDK/commit/4194684585a62e18ce68de64faa810bdb3f4f290))
* **examples:** let flow.py print whole grains ([4194684](https://github.com/qvest-digital/MFDK/commit/4194684585a62e18ce68de64faa810bdb3f4f290))


### Continuous Integration

* cache the libmxl build and split the long jobs ([#306](https://github.com/qvest-digital/MFDK/issues/306)) ([2ae2f99](https://github.com/qvest-digital/MFDK/commit/2ae2f99d3f86d33e40e7d9c55bf496b92080beb3))
* start jobs as soon as their inputs are built ([#304](https://github.com/qvest-digital/MFDK/issues/304)) ([2c48485](https://github.com/qvest-digital/MFDK/commit/2c484850e6c96daffb2d4faafa6186d702cf9777))

## [0.1.0-rc.5](https://github.com/qvest-digital/MFDK/compare/v0.1.0-rc.4...v0.1.0-rc.5) (2027-01-01)


### Features

* **cli:** add the source template to mfdk new ([#302](https://github.com/qvest-digital/MFDK/issues/302)) ([37bf43e](https://github.com/qvest-digital/MFDK/commit/37bf43ea90f9dbd24601b304bdb0ce936e27cb79))
* **cli:** let a scaffold's image build limit its compile jobs ([#300](https://github.com/qvest-digital/MFDK/issues/300)) ([a680653](https://github.com/qvest-digital/MFDK/commit/a6806536734b3562e858ce61610a3ae1d4317661))

## [0.1.0-rc.4](https://github.com/qvest-digital/MFDK/compare/v0.1.0-rc.3...v0.1.0-rc.4) (2027-01-01)


### Bug Fixes

* **harness:** lend a data output its declared length ([#298](https://github.com/qvest-digital/MFDK/issues/298)) ([8f3a6f8](https://github.com/qvest-digital/MFDK/commit/8f3a6f880bdd50b0f86a8189b2a6bbca9fe78399))

## [0.1.0-rc.3](https://github.com/qvest-digital/MFDK/compare/v0.1.0-rc.2...v0.1.0-rc.3) (2026-12-31)


### Features

* **cli:** print the version and the usage of `mfdk` ([92fd793](https://github.com/qvest-digital/MFDK/commit/92fd793e812b5e198ee18c9681ce9f48696f3f08))
* **describe:** give compute code the frame size of its video ports ([92fd793](https://github.com/qvest-digital/MFDK/commit/92fd793e812b5e198ee18c9681ce9f48696f3f08))
* **runtime:** set the label and group hint of an output per instance ([92fd793](https://github.com/qvest-digital/MFDK/commit/92fd793e812b5e198ee18c9681ce9f48696f3f08))


### Bug Fixes

* **cli:** say what a short MXL history stops and what it only narrows ([92fd793](https://github.com/qvest-digital/MFDK/commit/92fd793e812b5e198ee18c9681ce9f48696f3f08))
* **runtime:** name the reason when a single instance refuses an input's flow ([92fd793](https://github.com/qvest-digital/MFDK/commit/92fd793e812b5e198ee18c9681ce9f48696f3f08))
* **runtime:** pass the image self-check without real-time priority and without a network ([92fd793](https://github.com/qvest-digital/MFDK/commit/92fd793e812b5e198ee18c9681ce9f48696f3f08))
* **runtime:** render an input's black fill before the first tick is chosen ([92fd793](https://github.com/qvest-digital/MFDK/commit/92fd793e812b5e198ee18c9681ce9f48696f3f08))

## [0.1.0-rc.2](https://github.com/qvest-digital/MFDK/compare/v0.1.0-rc.1...v0.1.0-rc.2) (2026-12-31)


### Features

* **cli:** ship skills to port a function and to upgrade one without a checkout ([d296378](https://github.com/qvest-digital/MFDK/commit/d296378f5a506ce68d0c8877a4176cdc37d89616))


### Bug Fixes

* **cli:** move functions from release to release in the upgrade skill ([d296378](https://github.com/qvest-digital/MFDK/commit/d296378f5a506ce68d0c8877a4176cdc37d89616))
* **golden:** apply a command inside a block at the next tick, as the runtime does ([d296378](https://github.com/qvest-digital/MFDK/commit/d296378f5a506ce68d0c8877a4176cdc37d89616))


### Build System

* **deps:** bump golang.org/x/text from 0.9.0 to 0.39.0 in /chart/tests ([#293](https://github.com/qvest-digital/MFDK/issues/293)) ([68aa3eb](https://github.com/qvest-digital/MFDK/commit/68aa3eb3389700faf8754f5f64515a78cad4b443))

## [0.1.0-rc.1](https://github.com/qvest-digital/MFDK/releases/tag/v0.1.0-rc.1) (2026-12-31)

The first release candidate of the MFDK, a Rust library with a C interface for writing media functions on Media eXchange Layer (MXL) flows.

### Features

* A function declares its inputs, outputs, parameters and commands, and computes one tick at a time. The runtime reads and writes the video, audio and data flows and applies each command at a set tick.
* The same function runs as one process or as a set of replicas that write the same output.
* The runtime serves the HTTP API, sign-in, NMOS and metrics from the declaration, and the files of a web UI that the function brings.
* `mfdk new` scaffolds a function, `mfdk check` and `mfdk bless` verify it and its recorded results, and `mfdk skills sync` installs instructions for coding agents.
* Signed runtime, witness and builder images for amd64 and arm64, a Helm library chart and a bill of materials.

[Install](https://github.com/qvest-digital/MFDK/blob/v0.1.0-rc.1/docs/guides/install.md) starts a function on this release. [Known limits](https://github.com/qvest-digital/MFDK/blob/v0.1.0-rc.1/docs/concepts/limits.md) says which updates keep the output of a running set and which faults interrupt it.
