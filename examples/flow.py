"""Reads or writes a video or data flow in the MXL domain at /run/mxl.

usage: flow.py read ID COUNT [BYTES]  read the next COUNT grains, then print of
                                      each the first BYTES bytes, 32 unless given
       flow.py write DEF.json FILE    write FILE as every grain of a new flow

It loads libmxl from /opt/mxl, as the builder image holds it.
docs/guides/local.md runs it beside a function.
"""

import ctypes as c
import signal
import sys

GRAIN_INVALID = 1  # MXL_GRAIN_FLAG_INVALID
SECOND = c.c_uint64(1_000_000_000)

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


def read(domain, flow_id, count, shown=32):
    flow, grain, data = c.c_void_p(), Grain(), c.POINTER(c.c_uint8)()
    call("mxlCreateFlowReader", domain, flow_id.encode(), b"", c.byref(flow))
    call("mxlFlowReaderGetConfigInfo", flow, config)
    first = mxl.mxlGetCurrentIndex(rate)
    grains = []
    try:
        for index in range(first, first + int(count)):
            call("mxlFlowReaderGetGrain", flow, c.c_uint64(index), SECOND, c.byref(grain), c.byref(data))
            content = c.string_at(data, min(grain.size, int(shown)))
            grains.append((index, grain.flags, grain.size, content))
    finally:
        # Not between two reads: printing a video grain can take longer than a
        # grain lasts, and the reader falls behind the flow's history.
        for index, flags, size, content in grains:
            valid = "invalid" if flags & GRAIN_INVALID else "valid"
            cut = "..." if len(content) < size else ""
            print(index, valid, size, "bytes", content.hex() + cut)


def write(domain, definition, content):
    with open(definition, "rb") as d, open(content, "rb") as f:
        definition, content = d.read(), f.read()
    flow, grain, data = c.c_void_p(), Grain(), c.POINTER(c.c_uint8)()
    call("mxlCreateFlowWriter", domain, definition, b"", c.byref(flow), config, c.byref(c.c_bool()))
    # Releasing the writer removes the flow.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit())
    try:
        index = mxl.mxlGetCurrentIndex(rate)
        while True:
            call("mxlFlowWriterOpenGrain", flow, c.c_uint64(index), c.byref(grain), c.byref(data))
            if len(content) > grain.size:
                sys.exit(f"{len(content)} bytes do not fit a grain of {grain.size}")
            c.memmove(data, content, len(content))
            grain.flags &= ~GRAIN_INVALID
            grain.size, grain.valid_slices = len(content), grain.total_slices
            call("mxlFlowWriterCommitGrain", flow, c.byref(grain))
            index += 1
            mxl.mxlSleepForNs(c.c_uint64(mxl.mxlGetNsUntilIndex(c.c_uint64(index), rate)))
    finally:
        mxl.mxlReleaseFlowWriter(domain, flow)


# Each verb and the argument counts it takes.
verbs = {"read": (read, (4, 5)), "write": (write, (4,))}
verb, counts = verbs.get("".join(sys.argv[1:2]), (None, ()))
if len(sys.argv) not in counts:
    sys.exit(__doc__)
config = (c.c_uint8 * 192)()  # mxlFlowConfigInfo
rate = c.byref(config, 24)  # its common.grainRate
domain = c.c_void_p(mxl.mxlCreateInstance(b"/run/mxl", b""))
if not domain:
    sys.exit("no MXL domain at /run/mxl")
verb(domain, *sys.argv[2:])
