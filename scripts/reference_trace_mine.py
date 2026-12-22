#!/usr/bin/env python3
"""Mine a reference trace for synchronization evidence.

Reads a the native reference port log (NATIVE_TRACE_HANDLES=1 and/or
NATIVE_TRACE_RESUME=1) or a Wine server trace (WINEDEBUG=+server,...,
see scripts/reference-trace.sh) and prints compact tables:

BareMetal
  * handle creations with their caller chain, semaphore initial/max,
  * wait/timeout/release records and the periodic semaphore ledger,
  * the handles waited most, and every handle waited but never released.

Wine
  * server objects created per type, with wait/satisfied/timeout counts,
  * the objects waited most, and every object waited but never released.

Wine traces show wineserver objects, not guest RIPs, and events are often
signalled inside the process without a server request, so a Wine
"never released" row is a lead to check, not proof of a leak.

Usage:
    python3 scripts/reference_trace_mine.py <log> [--kind auto|baremetal|wine] [--top N]
"""
import argparse
import re
import sys
from collections import defaultdict

# ---------------------------------------------------------------- helpers

def open_lines(path):
    with open(path, "r", errors="replace") as f:
        return f.readlines()


def short_chain(chain, limit=4):
    parts = [p.strip() for p in (chain or "").split(",") if p.strip()]
    if not parts:
        return "-"
    text = " ".join(parts[:limit])
    if len(parts) > limit:
        text += " ..."
    return text


def detect_kind(lines):
    baremetal = wine = 0
    for line in lines[:20000]:
        if "made at image+" in line or line.startswith("resume rip ") or "ledger 0x" in line:
            baremetal += 1
        if re.match(r"^[0-9a-f]{4}: ", line):
            wine += 1
    if baremetal == wine == 0:
        return "baremetal" if any("baremetal" in l.lower() for l in lines[:100]) else "wine"
    return "baremetal" if baremetal >= wine else "wine"


# ---------------------------------------------------------------- BareMetal

BM_HANDLE = re.compile(r"handle (0x[0-9a-fA-F]+) \((\w+)\) made at image\+ \[([^\]]*)\]")
BM_SEM = re.compile(r"semaphore (0x[0-9a-fA-F]+) initial (-?\d+) max (-?\d+)")
BM_WATCH = re.compile(
    r"watch (0x[0-9a-fA-F]+): (wait got it|wait timed out|multi wait got it|release) "
    r"\((\d+)\) at image\+ \[([^\]]*)\]"
)
BM_LEDGER = re.compile(r"ledger (0x[0-9a-fA-F]+) made at \[([^\]]*)\]: released (\d+), taken (\d+)")
BM_RESUME = re.compile(r"^resume rip (0x[0-9a-fA-F]+) ret (0x[0-9a-fA-F]+) rsp (0x[0-9a-fA-F]+)")
BM_THREAD_END = re.compile(r"title thread ends, code (0x[0-9a-fA-F]+)")


def mine_baremetal(path, lines, top):
    objects = {}

    def obj(handle):
        if handle not in objects:
            objects[handle] = {
                "handle": handle,
                "kind": "?",
                "chain": [],
                "last_chain": [],
                "waits": 0,
                "timeouts": 0,
                "releases": 0,
                "ledger_released": None,
                "ledger_taken": None,
                "sem": None,
            }
        return objects[handle]

    resumes = []
    thread_ends = 0
    for line in lines:
        m = BM_HANDLE.search(line)
        if m:
            o = obj(int(m.group(1), 16))
            o["kind"] = m.group(2)
            o["chain"] = [p.strip() for p in m.group(3).split(",") if p.strip()]
            continue
        m = BM_SEM.search(line)
        if m:
            o = obj(int(m.group(1), 16))
            if o["kind"] == "?":
                o["kind"] = "semaphore"
            o["sem"] = (int(m.group(2)), int(m.group(3)))
            continue
        m = BM_WATCH.search(line)
        if m:
            o = obj(int(m.group(1), 16))
            what = m.group(2)
            if what in ("wait got it", "multi wait got it"):
                o["waits"] += 1
            elif what == "wait timed out":
                o["timeouts"] += 1
            else:
                o["releases"] += 1
            o["last_chain"] = [p.strip() for p in m.group(4).split(",") if p.strip()]
            continue
        m = BM_LEDGER.search(line)
        if m:
            o = obj(int(m.group(1), 16))
            o["ledger_released"] = int(m.group(3))
            o["ledger_taken"] = int(m.group(4))
            if not o["chain"]:
                o["chain"] = [p.strip() for p in m.group(2).split(",") if p.strip()]
            continue
        m = BM_RESUME.match(line)
        if m:
            resumes.append(m.groups())
            continue
        if BM_THREAD_END.search(line):
            thread_ends += 1

    def taken(o):
        return o["ledger_taken"] if o["ledger_taken"] is not None else o["waits"]

    def released(o):
        return o["ledger_released"] if o["ledger_released"] is not None else o["releases"]

    print(f"== BareMetal handle trace: {path} ==")
    print(
        f"objects: {len(objects)}  resume records: {len(resumes)}  "
        f"title thread exits: {thread_ends}"
    )
    print()
    print(
        f"{'handle':>9} {'kind':<10} {'sem':>7} {'waits':>6} {'tout':>5} "
        f"{'rel':>5} {'ledger r/t':>11}  caller"
    )
    for o in sorted(objects.values(), key=lambda o: o["handle"]):
        sem = f"{o['sem'][0]}/{o['sem'][1]}" if o["sem"] else "-"
        ledger = (
            f"{o['ledger_released']}/{o['ledger_taken']}"
            if o["ledger_taken"] is not None
            else "-"
        )
        chain = o["last_chain"] or o["chain"]
        print(
            f"{o['handle']:#9x} {o['kind']:<10} {sem:>7} {taken(o):>6} {o['timeouts']:>5} "
            f"{released(o):>5} {ledger:>11}  {short_chain(','.join(chain))}"
        )

    print("\n-- top handles by wait count --")
    ranked = sorted(
        objects.values(), key=lambda o: (taken(o) + o["timeouts"], o["timeouts"]), reverse=True
    )
    shown = 0
    for o in ranked:
        if taken(o) + o["timeouts"] == 0:
            break
        if shown >= top:
            break
        shown += 1
        print(
            f"{o['handle']:#9x} {o['kind']:<10} waits={taken(o):<5} timeouts={o['timeouts']:<4} "
            f"released={released(o):<5} caller={short_chain(','.join(o['chain']))}"
        )
    if not shown:
        print("none")

    print("\n-- waited but never released --")
    bad = [o for o in objects.values() if taken(o) > released(o)]
    if not bad:
        print("none")
    for o in sorted(bad, key=lambda o: taken(o), reverse=True):
        print(
            f"{o['handle']:#9x} {o['kind']:<10} taken={taken(o)} released={released(o)} "
            f"timeouts={o['timeouts']} made-at={short_chain(','.join(o['chain']))}"
        )
    timed_out = [o for o in objects.values() if o["timeouts"] and taken(o) == 0]
    if timed_out:
        print(f"note: {len(timed_out)} handle(s) only timed out (never acquired):", end="")
        print(" ".join(f"{o['handle']:#x}" for o in timed_out[:top]))


# ---------------------------------------------------------------- Wine

WINE_PREFIX = re.compile(r"^([0-9a-f]{4}): (.*)$")
WINE_CREATE_REQ = re.compile(r"^create_([a-z_]+)\((?!\))")
WINE_CREATE_RES = re.compile(r"^create_([a-z_]+)\(\) = (\S+) \{(.*)\}\s*$")
WINE_SELECT_REQ = re.compile(r"^select\( .*?data=\{(\w+),handles=\{([^}]*)\}\}")
WINE_SELECT_RES = re.compile(r"^select\(\) = (\w+)")
WINE_CLOSE = re.compile(r"^close_handle\( handle=([0-9a-fA-F]+) \)")
WINE_OP = re.compile(
    r"^(set_event|reset_event|release_mutex|release_semaphore|abandon_mutex)\( handle=([0-9a-fA-F]+)"
)
FIELD = re.compile(r"(\w+)=([0-9a-fA-F]+)")
HANDLE_FIELDS = {
    "handle", "hkey", "event", "keyed_event", "mutex", "semaphore", "timer", "file",
    "mapping", "thread", "process", "window", "class", "device", "desktop", "winstation",
    "pipe", "port", "completion", "job", "directory", "symlink", "token", "change",
}
NON_HANDLE = {
    "access", "attributes", "options", "rootdir", "status", "flags", "max", "initial",
    "size", "index", "cookie", "prev_apc", "apc_handle", "signaled", "manual_reset",
    "initial_state", "timeout", "period", "expire", "mask", "key", "value", "type",
    "total", "data", "namelen", "len", "id", "tid", "pid", "affinity", "priority",
}


def result_handle(text):
    fields = FIELD.findall(text)
    for name, value in fields:
        if name in HANDLE_FIELDS:
            return int(value, 16), name
    for name, value in fields:
        if name not in NON_HANDLE and len(value) <= 8:
            return int(value, 16), name
    return None, None


def mine_wine(path, lines, top):
    objects = []
    current = {}
    pending_create = {}
    pending_wait = {}
    waits_total = satisfied_total = timeout_total = 0

    def new_obj(handle, kind, tid, status, lineno):
        o = {
            "handle": handle, "kind": kind, "creator": tid, "status": status,
            "line": lineno, "waits": 0, "satisfied": 0, "timeouts": 0,
            "signals": 0, "closed": False, "wait_all": False,
        }
        objects.append(o)
        current[handle] = o
        return o

    for lineno, line in enumerate(lines, 1):
        m = WINE_PREFIX.match(line)
        if not m:
            continue
        tid, body = m.group(1), m.group(2).rstrip("\n")

        m = WINE_CREATE_RES.match(body)
        if m:
            kind, status, fields = m.group(1), m.group(2), m.group(3)
            req = pending_create.pop(tid, None)
            if req:
                kind = req[0]
            handle, _field = result_handle(fields)
            if handle is None:
                continue
            if handle in current:
                # The server reused a handle whose close was not in the trace.
                current[handle]["closed"] = True
            new_obj(handle, kind, tid, status, lineno)
            continue

        m = WINE_CREATE_REQ.match(body)
        if m:
            pending_create[tid] = (m.group(1), lineno)
            continue

        m = WINE_SELECT_REQ.match(body)
        if m:
            wait_kind, handle_text = m.group(1), m.group(2)
            targets = []
            for item in handle_text.split(","):
                item = item.strip()
                if not item:
                    continue
                h = int(item, 16)
                o = current.get(h)
                if o is None:
                    o = new_obj(h, "unknown", tid, "-", lineno)
                o["waits"] += 1
                if wait_kind == "WAIT_ALL":
                    o["wait_all"] = True
                waits_total += 1
                targets.append(o)
            if targets:
                pending_wait[tid] = {"objs": targets, "all": wait_kind == "WAIT_ALL"}
            continue

        m = WINE_SELECT_RES.match(body)
        if m:
            status = m.group(1)
            p = pending_wait.get(tid)
            if status == "PENDING" or p is None:
                continue
            pending_wait.pop(tid, None)
            if status == "TIMEOUT":
                timeout_total += len(p["objs"])
                for o in p["objs"]:
                    o["timeouts"] += 1
            elif status == "0":
                credited = p["objs"] if p["all"] else p["objs"][:1]
                satisfied_total += len(credited)
                for o in credited:
                    o["satisfied"] += 1
            # KERNEL_APC and other returns do not satisfy the wait.
            continue

        m = WINE_CLOSE.match(body)
        if m:
            h = int(m.group(1), 16)
            o = current.pop(h, None)
            if o is not None:
                o["closed"] = True
            continue

        m = WINE_OP.match(body)
        if m:
            o = current.get(int(m.group(2), 16))
            if o is not None:
                o["signals"] += 1

    def never_released(o):
        return o["waits"] > 0 and not o["closed"] and o["satisfied"] == 0 and o["signals"] == 0

    by_kind = defaultdict(lambda: {"created": 0, "open": 0, "waits": 0, "sat": 0, "tout": 0, "susp": 0})
    for o in objects:
        k = by_kind[o["kind"]]
        k["created"] += 1
        k["waits"] += o["waits"]
        k["sat"] += o["satisfied"]
        k["tout"] += o["timeouts"]
        if never_released(o):
            k["susp"] += 1
    for o in current.values():
        by_kind[o["kind"]]["open"] += 1

    print(f"== Wine server trace: {path} ==")
    print(
        f"objects: {len(objects)}  open at end: {len(current)}  wait requests: {waits_total}  "
        f"satisfied: {satisfied_total}  timeouts: {timeout_total}  "
        f"pending at end: {len(pending_wait)}"
    )
    print()
    print(f"{'kind':<14} {'created':>8} {'open':>6} {'waits':>7} {'sat':>6} {'tout':>6} {'never-rel':>10}")
    for kind, k in sorted(by_kind.items(), key=lambda kv: (kv[1]["waits"], kv[1]["created"]), reverse=True):
        print(
            f"{kind:<14} {k['created']:>8} {k['open']:>6} {k['waits']:>7} {k['sat']:>6} "
            f"{k['tout']:>6} {k['susp']:>10}"
        )

    print("\n-- top objects by wait count --")
    ranked = sorted((o for o in objects if o["waits"]), key=lambda o: (o["waits"], o["timeouts"]), reverse=True)
    if not ranked:
        print("none")
    for o in ranked[:top]:
        print(
            f"h={o['handle']:04x} {o['kind']:<12} line={o['line']:<7} waits={o['waits']:<5} "
            f"sat={o['satisfied']:<5} tout={o['timeouts']:<4} closed={'yes' if o['closed'] else 'no':<3} "
            f"signals={o['signals']} creator={o['creator']}"
        )

    print("\n-- waited but never released --")
    bad = [o for o in objects if never_released(o)]
    if not bad:
        print("none")
    per_kind = defaultdict(int)
    for o in bad:
        per_kind[o["kind"]] += 1
    if bad:
        print("summary: " + "  ".join(f"{k}={n}" for k, n in sorted(per_kind.items(), key=lambda kv: -kv[1])))
    for o in sorted(bad, key=lambda o: (o["waits"], o["timeouts"]), reverse=True)[:top]:
        print(
            f"h={o['handle']:04x} {o['kind']:<12} line={o['line']:<7} waits={o['waits']:<5} "
            f"tout={o['timeouts']:<4} creator={o['creator']} status={o['status']}"
        )
    if len(bad) > top:
        print(f"... {len(bad) - top} more")
    print(
        "\nnote: Wine traces show server objects, not guest RIPs; events signalled in-process\n"
        "      leave no server request, so a never-released row is a lead, not a leak proof."
    )


# ---------------------------------------------------------------- main

def main(argv):
    parser = argparse.ArgumentParser(description="Mine a the native reference port or Wine reference trace.")
    parser.add_argument("log", help="log produced by scripts/reference-trace.sh")
    parser.add_argument("--kind", choices=("auto", "baremetal", "wine"), default="auto")
    parser.add_argument("--top", type=int, default=15, help="rows in ranked tables (default 15)")
    args = parser.parse_args(argv)

    lines = open_lines(args.log)
    kind = detect_kind(lines) if args.kind == "auto" else args.kind
    if kind == "baremetal":
        mine_baremetal(args.log, lines, max(args.top, 1))
    else:
        mine_wine(args.log, lines, max(args.top, 1))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
