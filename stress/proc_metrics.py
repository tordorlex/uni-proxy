#!/usr/bin/env python3
"""Read another local process's RSS, open-fd count and CPU time on macOS.

The Node soak harness reads /proc directly on Linux and calls this helper on
macOS. Output is a single JSON object on stdout. rusage_info CPU fields are in
mach absolute-time ticks, so they are converted with mach_timebase_info.
"""

import ctypes
import json
import struct
import sys

RUSAGE_INFO_V2 = 2
PROC_PIDLISTFDS = 1


def main() -> int:
    if len(sys.argv) != 2:
        print(json.dumps({"error": "usage: proc_metrics.py <pid>"}))
        return 2
    try:
        pid = int(sys.argv[1])
    except ValueError:
        print(json.dumps({"error": "pid must be an integer"}))
        return 2

    try:
        lib = ctypes.CDLL("/usr/lib/libproc.dylib")
    except OSError as exc:
        print(json.dumps({"error": str(exc)}))
        return 1

    rusage = ctypes.create_string_buffer(2048)
    result = lib.proc_pid_rusage(ctypes.c_int(pid), ctypes.c_int(RUSAGE_INFO_V2), rusage)
    if result != 0:
        print(json.dumps({"error": "proc_pid_rusage failed"}))
        return 1

    # struct rusage_info_v2: ri_uuid[16] then eight u64 fields; ri_user_time is
    # at offset 16, ri_system_time at 24 and ri_resident_size at 64. CPU time is
    # reported in mach absolute-time ticks (not nanoseconds).
    try:
        system = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
        timebase = (ctypes.c_uint32 * 2)()
        if system.mach_timebase_info(timebase) != 0:
            raise RuntimeError("mach_timebase_info failed")
        tick_seconds = (timebase[0] / timebase[1]) / 1_000_000_000.0
    except Exception as exc:
        print(json.dumps({"error": str(exc)}))
        return 1

    user_ticks, system_ticks = struct.unpack_from("<QQ", rusage.raw, 16)
    resident_size = struct.unpack_from("<Q", rusage.raw, 64)[0]
    cpu_user_sec = user_ticks * tick_seconds
    cpu_system_sec = system_ticks * tick_seconds

    fd_buffer = ctypes.create_string_buffer(1 << 20)
    returned = lib.proc_pidinfo(
        ctypes.c_int(pid),
        ctypes.c_int(PROC_PIDLISTFDS),
        ctypes.c_uint64(0),
        fd_buffer,
        ctypes.c_int(1 << 20),
    )
    fds = returned // 8 if returned > 0 else -1

    print(
        json.dumps(
            {
                "rssBytes": resident_size,
                "fds": fds,
                "cpuUserSec": cpu_user_sec,
                "cpuSystemSec": cpu_system_sec,
                "cpuTotalSec": cpu_user_sec + cpu_system_sec,
            }
        )
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
