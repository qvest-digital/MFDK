"""Reads, records, writes or compares video or data flows in the MXL domain at
/run/mxl.

usage: flow.py read ID COUNT [BYTES]
           read the next COUNT grains, then print the first BYTES bytes of
           each, 32 unless given
       flow.py record ID COUNT FILE
           write the next COUNT grains to FILE, one after the other. FILE
           belongs in memory, such as /dev/shm: a disk can stall for longer
           than the flow's history. An invalid or overwritten grain is printed
           and leaves zeros in its place, and the exit status is 1. So it is
           where the flow stops, or a grain has another length than those
           before it, which ends the recording
       flow.py write DEF.json FILE [BYTES]
           write FILE to a new flow, over and over: FILE holds N grains of
           BYTES bytes, a full grain of the flow unless given, and the flow's
           grain INDEX is number INDEX % N of them, from 0. A FILE of at most
           BYTES bytes is one grain
       flow.py compare ID ID COUNT [OFFSET]
           compare the next COUNT grains of the first flow with those OFFSET
           indices later in the second, 0 unless given, and print each that
           is not valid and equal in both. The exit status is 0 if none was

It loads libmxl from /opt/mxl, as the builder image holds it.
docs/guides/local.md runs it beside a function.
"""

import ctypes as c
import signal
import sys

GRAIN_INVALID = 1  # MXL_GRAIN_FLAG_INVALID
SECOND = c.c_uint64(1_000_000_000)
# MXL_ERR_OUT_OF_RANGE_TOO_LATE, MXL_ERR_OUT_OF_RANGE_TOO_EARLY,
# MXL_ERR_TIMEOUT and, of a flow that is gone, MXL_ERR_FLOW_INVALID.
MISSING = {3: "overwritten", 4: "not written", 7: "not written", 11: "not written"}

mxl = c.CDLL("/opt/mxl/lib/libmxl.so.1")
mxl.mxlCreateInstance.restype = c.c_void_p
mxl.mxlGetCurrentIndex.restype = c.c_uint64
mxl.mxlGetNsUntilIndex.restype = c.c_uint64


class Grain(c.Structure):
    """mxlGrainInfo of mxl/flow.h."""

    _fields_ = [
        ("version", c.c_uint32),
        ("struct_size", c.c_uint32),
        ("index", c.c_uint64),
        ("flags", c.c_uint32),
        ("size", c.c_uint32),
        ("total_slices", c.c_uint16),
        ("valid_slices", c.c_uint16),
        ("reserved", c.c_uint8 * 4068),
    ]


def call(name, *args):
    status = getattr(mxl, name)(*args)
    if status:
        sys.exit(f"{name}: status {status}")


def reader(domain, flow_id):
    flow = c.c_void_p()
    call("mxlCreateFlowReader", domain, flow_id.encode(), b"", c.byref(flow))
    call("mxlFlowReaderGetConfigInfo", flow, config)
    return flow


def fetch(flow, index):
    """Waits up to 1 s for a grain and returns its state and a copy of it."""
    grain, data = Grain(), c.POINTER(c.c_uint8)()
    index, out = c.c_uint64(index), (c.byref(grain), c.byref(data))
    status = mxl.mxlFlowReaderGetGrain(flow, index, SECOND, *out)
    copied = grain.index
    content = b"" if status else c.string_at(data, grain.size)
    # Asked again, as the writer may have come round during the copy.
    status = status or mxl.mxlFlowReaderGetGrainNonBlocking(flow, index, *out)
    if status:
        return MISSING.get(status) or sys.exit(f"grain {index.value}: status {status}"), b""
    # A writer that died and came back leaves older grains where it wrote none.
    if not copied == grain.index == index.value:
        return "overwritten", b""
    return "invalid" if grain.flags & GRAIN_INVALID else "valid", content


def read(domain, flow_id, count, shown=32):
    flow, count, grains = reader(domain, flow_id), int(count), []
    first = mxl.mxlGetCurrentIndex(rate)
    for index in range(first, first + count):
        state, content = fetch(flow, index)
        if state in MISSING.values():
            break
        grains.append((index, state, len(content), content[: int(shown)]))
    # Not between two reads: printing a video grain can take longer than a
    # grain lasts, and the reader falls behind the flow's history.
    for index, valid, size, content in grains:
        cut = "..." if len(content) < size else ""
        print(index, valid, size, "bytes", content.hex() + cut)
    if len(grains) < count:
        sys.exit(f"{first + len(grains)} {state}")


def record(domain, flow_id, count, path):
    flow, count, size, done, lost = reader(domain, flow_id), int(count), 0, 0, 0
    with open(path, "wb") as f:
        first = mxl.mxlGetCurrentIndex(rate)
        for index in range(first, first + count):
            state, content = fetch(flow, index)
            if state != "valid":
                print(index, state)
                lost += 1
            elif size not in (0, len(content)):
                print(f"{index} has {len(content)} bytes, the grains before it {size}")
                lost += 1
                break
            else:
                size = len(content)
                f.seek(done * size)
                f.write(content)
            if state == "not written":
                break  # The flow stopped.
            done += 1
        f.truncate(done * size)
    print(done, "grains of", size, "bytes from index", first)
    sys.exit(lost > 0)


def first_difference(a, b):
    """The first byte that differs. A loop over the bytes of a video grain
    takes longer than the grain lasts."""
    low, high = 0, max(len(a), len(b))
    while high - low > 1:
        middle = (low + high) // 2
        if a[low:middle] == b[low:middle]:
            low = middle
        else:
            high = middle
    return low


def compare(domain, first_id, second_id, count, offset=0):
    first = reader(domain, first_id)
    first_rate = config[24:40]
    second = reader(domain, second_id)
    if config[24:40] != first_rate:
        sys.exit("the flows have different grain rates")
    count, offset = int(count), int(offset)
    equal = different = invalid = 0
    start = mxl.mxlGetCurrentIndex(rate)
    for index in range(start, start + count):
        a_state, a = fetch(first, index)
        b_state, b = fetch(second, index + offset)
        if a_state == b_state == "valid":
            if a == b:
                equal += 1
            else:
                different += 1
                print(index, "different from byte", first_difference(a, b))
            continue
        print(index, f"first {a_state}, second {b_state}")
        if "not written" in (a_state, b_state):
            break  # A flow stopped. The grains left count as missing.
        if "overwritten" not in (a_state, b_state):
            invalid += 1
    missing = count - equal - different - invalid
    print(f"{equal} equal, {different} different, {invalid} invalid, {missing} missing")
    sys.exit(equal != count)


def write(domain, definition, content, size=0):
    with open(definition, "rb") as d, open(content, "rb") as f:
        definition, content = d.read(), f.read()
    flow, grain, data = c.c_void_p(), Grain(), c.POINTER(c.c_uint8)()
    call("mxlCreateFlowWriter", domain, definition, b"", c.byref(flow), config, c.byref(c.c_bool()))
    # Releasing the writer removes the flow.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit())
    try:
        index = mxl.mxlGetCurrentIndex(rate)
        call("mxlFlowWriterOpenGrain", flow, c.c_uint64(index), c.byref(grain), c.byref(data))
        # Not grain.size, which is the size last committed in this place.
        room = sum(slice_sizes) * grain.total_slices
        size = int(size) or room
        if size > room:
            sys.exit(f"{size} bytes do not fit a grain of {room}")
        if len(content) > size and len(content) % size:
            sys.exit(f"{len(content)} bytes are no whole number of grains of {size}")
        count = max(1, len(content) // size)
        while True:
            call("mxlFlowWriterOpenGrain", flow, c.c_uint64(index), c.byref(grain), c.byref(data))
            place = index % count * size
            part = content[place : place + size]
            c.memmove(data, part, len(part))
            grain.flags &= ~GRAIN_INVALID
            grain.size, grain.valid_slices = len(part), grain.total_slices
            call("mxlFlowWriterCommitGrain", flow, c.byref(grain))
            index += 1
            mxl.mxlSleepForNs(c.c_uint64(mxl.mxlGetNsUntilIndex(c.c_uint64(index), rate)))
    finally:
        mxl.mxlReleaseFlowWriter(domain, flow)


# Each verb and the argument counts it takes.
verbs = {
    "read": (read, (4, 5)),
    "record": (record, (5,)),
    "write": (write, (4, 5)),
    "compare": (compare, (5, 6)),
}
verb, counts = verbs.get("".join(sys.argv[1:2]), (None, ()))
if len(sys.argv) not in counts:
    sys.exit(__doc__)
config = (c.c_uint8 * 192)()  # mxlFlowConfigInfo
rate = c.byref(config, 24)  # its common.grainRate
slice_sizes = (c.c_uint32 * 4).from_buffer(config, 128)  # its discrete.sliceSizes
domain = c.c_void_p(mxl.mxlCreateInstance(b"/run/mxl", b""))
if not domain:
    sys.exit("no MXL domain at /run/mxl")
verb(domain, *sys.argv[2:])
