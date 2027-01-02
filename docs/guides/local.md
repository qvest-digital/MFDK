# Run a function on this machine

This guide starts a function's image in Docker, without a cluster, and looks
at the grains it writes. The function runs as a singleton in an MXL domain
of its own: a directory in shared memory that also holds the flows it reads.

It uses the scaffold `demo` and its image `demo:local`, from
[Your first function](first-function.md#5-build-its-image), and the builder
image from [Install](install.md#5-start-a-function). It also needs `jq` and
`curl`, and step 5 `python3`. `examples/flow.py` is in the releases after
0.1.0-rc.2; `record`, `compare` and files of several grains in those after
0.1.0-rc.6. Run every command in one shell, in the MFDK checkout. For another
function change `fn`, the image and the ports.

```mermaid
flowchart LR
  write["flow.py write"] -- input flow --> domain[("$run/mxl")]
  domain --> function["the function's container"]
  function -- output flow --> domain
  domain --> read["flow.py read, record, compare"]
  curl -- "commands :8080, metrics :9090" --> function
```

## 1. Create the domain and the configuration

```sh
fn=../functions/demo
run=/dev/shm/mfdk-$(basename "$fn")
mkdir -p "$run/mxl" "$run/config"
echo '{"id": "5f0e6a4e-0c4e-4c3e-9a3b-0d5c7a1b2c3d"}' > "$run/mxl/domain_def.json"
echo '{"urn:x-mxl:option:history_duration/v1.0": 300000000}' > "$run/mxl/options.json"
echo '{}' > "$run/config/parameters.json"
cat > "$run/config/io.json" <<'EOF'
[{"direction": "Output", "port": "count", "type": "MxlFlow", "id": "3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b"}]
EOF
```

- `options.json` holds how long the domain's flows stay readable, here 300 ms
  in ns. With libmxl's default of 200 ms a function starts too, unless it
  writes ahead, but a reader has less than its full margin at about 30
  grains a second or fewer: 25 a second need 240 ms. `mfdk check` names what
  a function's outputs need ([History](../reference/check.md#history)).
- `parameters.json` holds the parameters that differ from their defaults,
  by name.
- `io.json` has one entry per port, inputs included, with a flow id of your
  choice.

## 2. Start it

```sh
docker run -d --name mfdk-local --user "$(id -u):$(id -g)" \
  --cap-add SYS_NICE --cap-add IPC_LOCK \
  -v "$run/mxl:/run/mxl" -v "$run/config:/etc/mfdk/config:ro" \
  --tmpfs /store:mode=1777 -e MFDK_STORE=/store -e MFDK_MODE=1 \
  -e MFDK_DESCRIPTOR_DIGEST="$(jq -r .descriptor "$fn/mfdk.lock.json")" \
  -e MFDK_CHART_CONTRACT="$(sed -n '/^name = "mfdk"$/{n;s/version = "\(.*\)"/\1/p;}' "$fn/Cargo.lock")" \
  -e MFDK_API_LISTEN=0.0.0.0:8080 -e MFDK_AUTH_MODE=off \
  -p 127.0.0.1:8080:8080 -p 127.0.0.1:9090:9090 demo:local
curl -fsS --retry 30 --retry-delay 1 --retry-all-errors 127.0.0.1:9090/readyz
```

It prints the container's id, then `ok` once the function is ready; until
then `curl` reports why it tries again. After a change build the image anew:
the digest is the one of the binary in the image, or the start is refused.
A function on a pull domain starts the same way.

Where nothing turns ready, `docker logs mfdk-local` says why: a refused start
ends in an `exit.failed` record ([Start checks](../concepts/runtime.md#start-checks)).
The container stays: remove it with `docker rm -f mfdk-local` before the next
try. Where port 8080 or 9090 of this machine is taken, change the number after
`127.0.0.1:` in `-p`, and in the `curl` commands with it.

## 3. Read an output

[`flow.py`](../../examples/flow.py) reads a video or data flow with the
libmxl of the builder image:

```sh
flow() {
  docker run --rm --init --user "$(id -u):$(id -g)" -v "$run:/w" \
    -v "$run/mxl:/run/mxl" -v "$PWD/examples/flow.py:/flow.py:ro" \
    mfdk-builder:host python3 /flow.py "$@"
}
flow read 3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b 3
```

It prints each grain's index, whether it is valid, its size and its first 32
bytes, with `...` where the grain goes on. `demo` writes its count as
eight bytes, lowest first, here rising by 1 as in a fresh scaffold, and
commits the 4096 bytes an output has [unless it declares fewer](../reference/descriptor.md#length-of-a-data-grain):

```text
89936986101 valid 4096 bytes 5b01000000000000000000000000000000000000000000000000000000000000...
89936986102 valid 4096 bytes 5c01000000000000000000000000000000000000000000000000000000000000...
89936986103 valid 4096 bytes 5d01000000000000000000000000000000000000000000000000000000000000...
```

A number after the count sets how many bytes it prints, up to the whole
grain. This prints the eight of the count:

```sh
flow read 3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b 1 8
```

## 4. Send a command

```sh
curl -fsS -H 'Content-Type: application/json' -d '{"args": {"offset": 1000000}}' \
  127.0.0.1:8080/api/v1/commands/set_offset
flow read 3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b 5
curl -fsS 127.0.0.1:9090/metrics | grep '^mfdk_output_ticks_total'
```

The grains now hold counts above 1000000, which is `40420f` in these bytes.
The metrics count the ticks by outcome. On a loaded machine some are `late` or
`filled`, and a filled grain reads as `invalid`.

## 5. Feed an input

An input reads a flow another process writes into the same domain. That can
be a second function, started the same way with a `--name`, ports and a
`config` of its own and the same `$run/mxl`. For video and data `flow.py`
writes a file again and again as a new flow, from the flow's definition. The
file holds one grain or several, one after the other. This writes 1920x1080
v210 at 50 frames a second, ten greys from dark to light:

```sh
cat > "$run/source.json" <<'EOF'
{"id": "8f7e9be3-e818-4a43-92ff-e945410ed730",
 "label": "source", "description": "source", "parents": [],
 "tags": {"urn:x-nmos:tag:grouphint/v1.0": ["source:Video"]},
 "format": "urn:x-nmos:format:video", "media_type": "video/v210",
 "grain_rate": {"numerator": 50, "denominator": 1},
 "frame_width": 1920, "frame_height": 1080, "interlace_mode": "progressive",
 "colorspace": "BT709", "transfer_characteristic": "SDR",
 "components": [
  {"name": "Y", "width": 1920, "height": 1080, "bit_depth": 10},
  {"name": "Cb", "width": 960, "height": 1080, "bit_depth": 10},
  {"name": "Cr", "width": 960, "height": 1080, "bit_depth": 10}]}
EOF
python3 -c '
import sys
for grey in range(100, 1000, 90):
    word = grey | grey << 10 | grey << 20
    sys.stdout.buffer.write(word.to_bytes(4, "little") * (5120 // 4 * 1080))
' > "$run/greys.v210"
ready() {
  for try in $(seq 30); do
    flow read "$1" 1 > /dev/null 2>&1 && return
    sleep 1
  done
  echo "flow $1 cannot be read"
  return 1
}
flow write /w/source.json /w/greys.v210 &
ready 8f7e9be3-e818-4a43-92ff-e945410ed730
flow read 8f7e9be3-e818-4a43-92ff-e945410ed730 3
```

`ready` waits until the new flow can be read, for 30 tries at most.

The flow's grain `index` is number `index % 10` of the file, counted from 0,
so a test knows which picture a tick read. A file is cut into full grains of
the flow. Where the data grains in it are shorter, give their length:
`flow write DEF.json FILE 38`.

A line of v210 takes 128 bytes for each 48 pixels begun, 5120 for 1920. For
ancillary data the definition has the format `urn:x-nmos:format:data`, the
media type `video/smpte291`, an id, label, description, tags, parents and
`grain_rate`, and none of the other fields.

Give the input this id in `io.json`, and start the source before the function:
without a flow a function waits up to 120 s for it at its first start. Its
state is `mfdk_input_state` in the metrics.

## 6. Record and compare flows

`record` keeps whole grains of any video or data flow in a file, one after
the other, and prints how many, their length and the first one's index:

```sh
flow record 8f7e9be3-e818-4a43-92ff-e945410ed730 20 /w/recorded.v210
```

`$run` is memory, 5.5 MB for each grain here. Record there and copy the file
afterwards: a disk can stall for longer than the flow's history, and the
grains overwritten meanwhile are lost. `record` prints each one it lost or
that is invalid, leaves zeros in its place and ends with exit status 1. It
stops at a grain of another length than those before it.
`write` plays the file back; for data give it the length `record` printed.

`compare` reads two running flows at the same indices, such as an old and a
new function's outputs. Here the second flow plays the same file:

```sh
sed 's/8f7e9be3-e818-4a43-92ff-e945410ed730/2c1b7d52-93a6-4f0e-8d47-6b5a4c3d2e1f/' \
  "$run/source.json" > "$run/second.json"
flow write /w/second.json /w/greys.v210 &
ready 2c1b7d52-93a6-4f0e-8d47-6b5a4c3d2e1f
flow compare 8f7e9be3-e818-4a43-92ff-e945410ed730 2c1b7d52-93a6-4f0e-8d47-6b5a4c3d2e1f 50
```

It ends with exit status 0, as every grain was valid and equal:

```text
50 equal, 0 different, 0 invalid, 0 missing
```

A number after the count is an offset: grain `index` of the first flow is
compared with grain `index + offset` of the second, for a function that
writes the same content later, or earlier with a negative one. It has to stay
well below the grains the history holds, 15 here. One grain apart these two
flows differ, which ends with exit status 1:

```sh
flow compare 8f7e9be3-e818-4a43-92ff-e945410ed730 2c1b7d52-93a6-4f0e-8d47-6b5a4c3d2e1f 2 1 ||
  echo "exit status $?"
```

```text
89937063840 different from byte 0
89937063841 different from byte 0
0 equal, 2 different, 0 invalid, 0 missing
exit status 1
```

Each line starts with the first flow's index:

- **different**: both grains are valid, and the line names the first byte
  that differs. Where one grain is shorter, that is at the latest its length.
- **invalid**: a grain is marked so, as one its writer filled or skipped is.
  Its content is not compared.
- **missing**: a grain was `overwritten` before it was read, because the
  reader or the other flow was late, or `not written`: its flow stopped for
  1 s or is gone. That ends the comparison, and the grains left count as
  missing.

## 7. Remove it

```sh
docker stop mfdk-local && docker rm mfdk-local
docker ps -q --filter "volume=$run/mxl" | xargs -r docker stop
wait
rm -r "$run"
```

## What this does not show

- **Modes with replicas.** Lockstep and 2 + W need certificates, peers and a
  cluster: [`mfdk check --kind`](../reference/check.md#kind).
- **The chart**, its values, sign-in, probes and memory limits:
  [Deploy](deploy.md).
- **NMOS.** It stays off without `MFDK_NMOS_INSTANCE`
  ([Configuration](../concepts/nmos.md#configuration)).
- **Timing.** Nothing keeps other load off the function's CPUs, so its late
  ticks say little about a node set up for it, unless its own compute is slow.
  Put `mfdk_tick_load_ratio` in the `grep` of step 4: where its `_sum` over its
  `_count`, the mean time from a tick's wake to the end of `process` in tick
  periods, is near or above `computeUs` in tick periods, look at `process`
  first. It is wall clock, so a wait for a CPU counts too: measure with nothing
  else running.
- **Audio through `flow.py`**, which handles whole grains only. Take a second
  function as the source or the reader.
- **Commands after a removal.** They lie in the container's memory.
- **Secrets and devices.** A function that declares one needs `MFDK_SECRETS`
  and its files, or the device, passed to `docker run`.
