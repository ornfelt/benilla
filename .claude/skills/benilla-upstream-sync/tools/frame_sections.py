#!/usr/bin/env python3
"""Compare trimmed-bevy's recorded frame (frame.txt) with a built one, per schedule section.

The frame test (`game_plugins::frame`) writes the schedule it built to `frame.actual.txt` in the temp
dir when it differs from `crates/benilla-app/src/game_plugins/frame.txt`. A merge that adds or moves
systems takes only the sections its commit explains, by hand, while `Last` stays stale; this tool
lists the sections that differ, shows what changed in one of them with the order numbers stripped
(so a topological shift is told apart from a real change), and splices chosen sections of the
built frame into the recorded one.

Usage examples:
    # Which sections differ, and how many lines each gains and loses (numbers stripped)
    python frame_sections.py crates/benilla-app/src/game_plugins/frame.txt $TEMP/frame.actual.txt

    # The lines one section gains and loses, numbers stripped, and the systems that moved
    python frame_sections.py frame.txt frame.actual.txt --show Update --show postupdate

    # The same, with a unified diff of the section's numbered lines
    python frame_sections.py frame.txt frame.actual.txt --show Update --unified

    # Write the built Update and PostUpdate sections into the recorded file, the rest kept
    python frame_sections.py --recorded frame.txt --actual frame.actual.txt --take Update --take PostUpdate

    # Two built frames (e.g. stock Bevy against trimmed Bevy): are these sections the same text?
    python frame_sections.py gfx_frame.actual.txt tb_frame.actual.txt --same Update --same PostUpdate

    # Print the equivalent command instead of running
    python frame_sections.py frame.txt frame.actual.txt --take Update --debug
"""

import argparse
import difflib
import os
import re
import shlex
import sys
from collections import Counter

SECTION_PREFIX = "schedule "
HEADER = "(header)"
# "  12 benilla_app::x" -> "benilla_app::x"; "apply_deferred@354" -> "apply_deferred@"
ORDER_NUMBER = re.compile(r"^(\s*)\d+ ")
SYNC_POINT_NUMBER = re.compile(r"@\d+")
EXIT_DIFFERENT = 1
EXIT_USAGE = 2

if os.name == "nt":
    os.system("")  # enables ANSI escapes on the Windows console

RED, GREEN, YELLOW, CYAN, RESET = "\033[31m", "\033[32m", "\033[33m", "\033[36m", "\033[0m"


def info(msg):
    print(f"{CYAN}{msg}{RESET}")


def ok(msg):
    print(f"{GREEN}{msg}{RESET}")


def warn(msg):
    print(f"{YELLOW}{msg}{RESET}")


def err(msg):
    print(f"{RED}{msg}{RESET}", file=sys.stderr)


def read_sections(path):
    """The file as an ordered list of (name, lines), the lines before the first schedule first."""
    with open(path, encoding="utf-8", newline="") as f:
        lines = f.read().splitlines(keepends=True)
    sections = [(HEADER, [])]
    for line in lines:
        if line.startswith(SECTION_PREFIX):
            sections.append((line[len(SECTION_PREFIX):].strip(), [line]))
        else:
            sections[-1][1].append(line)
    return sections


def stripped(line):
    return SYNC_POINT_NUMBER.sub("@", ORDER_NUMBER.sub(r"\1", line.rstrip("\r\n")))


def find(sections, name, ignore_case):
    for i, (n, _) in enumerate(sections):
        if n == name or (ignore_case and n.lower() == name.lower()):
            return i
    return None


def gained_lost(old, new):
    a, b = Counter(map(stripped, old)), Counter(map(stripped, new))
    return sorted((b - a).elements()), sorted((a - b).elements())


def moved(old, new):
    """Lines kept as text whose order number changed: (text, old number, new number)."""
    def numbers(lines):
        out = {}
        for line in lines:
            m = ORDER_NUMBER.match(line)
            if m:
                out.setdefault(stripped(line), int(line.split()[0]))
        return out

    a, b = numbers(old), numbers(new)
    return [(t, a[t], b[t]) for t in a if t in b and a[t] != b[t]]


def debug_command(argv):
    exe = "python"
    script = os.path.abspath(__file__)
    if os.name == "nt":
        quoted = " ".join("'" + a.replace("'", "''") + "'" for a in argv)
        return f"& {exe} '{script}' {quoted}"
    return f"{exe} {shlex.quote(script)} {' '.join(shlex.quote(a) for a in argv)}"


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("recorded_pos", nargs="?", metavar="RECORDED", help="the recorded frame.txt")
    p.add_argument("actual_pos", nargs="?", metavar="ACTUAL", help="the built frame.actual.txt")
    p.add_argument("--recorded", help="the recorded frame.txt (same as RECORDED)")
    p.add_argument("--actual", help="the built frame.actual.txt (same as ACTUAL)")
    p.add_argument("--show", action="append", default=[], metavar="SECTION",
                   help="print what a section gains, loses and moves (repeatable)")
    p.add_argument("--unified", action="store_true", help="with --show, also a unified diff")
    p.add_argument("--take", action="append", default=[], metavar="SECTION",
                   help="write the built section into the recorded file (repeatable)")
    p.add_argument("--same", action="append", default=[], metavar="SECTION",
                   help="exit 0 only when the section is the same text in both (repeatable)")
    p.add_argument("--case-sensitive", action="store_true", help="match section names exactly")
    p.add_argument("--debug", action="store_true",
                   help="print an equivalent command reproducing the run instead of running it")
    args = p.parse_args()

    if args.debug:
        print(debug_command([a for a in sys.argv[1:] if a != "--debug"]))
        return 0
    recorded = args.recorded or args.recorded_pos
    actual = args.actual or args.actual_pos
    if not recorded or not actual:
        err("both the recorded and the built frame are needed")
        return EXIT_USAGE
    ignore_case = not args.case_sensitive
    rec, act = read_sections(recorded), read_sections(actual)

    names = [n for n, _ in rec] + [n for n, _ in act if find(rec, n, False) is None]
    differ = []
    for name in names:
        i, j = find(rec, name, False), find(act, name, False)
        old = rec[i][1] if i is not None else []
        new = act[j][1] if j is not None else []
        if old != new:
            gain, lose = gained_lost(old, new)
            differ.append(name)
            what = "only renumbered" if not gain and not lose else f"+{len(gain)} -{len(lose)}"
            warn(f"{name}: differs ({what}, {len(moved(old, new))} numbered lines moved)")
    if not differ:
        ok("the two frames are the same")

    for name in args.show:
        i, j = find(rec, name, ignore_case), find(act, name, ignore_case)
        if i is None or j is None:
            err(f"no section {name} in {'the recorded' if i is None else 'the built'} frame")
            return EXIT_USAGE
        old, new = rec[i][1], act[j][1]
        gain, lose = gained_lost(old, new)
        info(f"--- {rec[i][0]}: gains {len(gain)}, loses {len(lose)} (numbers stripped)")
        for line in gain:
            print(f"{GREEN}+ {line}{RESET}")
        for line in lose:
            print(f"{RED}- {line}{RESET}")
        shifts = moved(old, new)
        info(f"--- {rec[i][0]}: {len(shifts)} numbered lines moved")
        for text, a, b in shifts:
            print(f"  {a} -> {b}  {text.strip()}")
        if args.unified:
            sys.stdout.writelines(difflib.unified_diff(old, new, recorded, actual))

    status = 0
    for name in args.same:
        i, j = find(rec, name, ignore_case), find(act, name, ignore_case)
        if i is None or j is None or rec[i][1] != act[j][1]:
            warn(f"{name}: not the same text")
            status = EXIT_DIFFERENT
        else:
            ok(f"{name}: the same text")

    if args.take:
        for name in args.take:
            i, j = find(rec, name, ignore_case), find(act, name, ignore_case)
            if i is None or j is None:
                err(f"no section {name} in {'the recorded' if i is None else 'the built'} frame")
                return EXIT_USAGE
            rec[i] = (rec[i][0], act[j][1])
        with open(recorded, "w", encoding="utf-8", newline="") as f:
            for _, lines in rec:
                f.writelines(lines)
        ok(f"took {', '.join(args.take)} from {actual} into {recorded}")
    return status


if __name__ == "__main__":
    sys.exit(main())
