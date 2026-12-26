"""Makes patch files for the `patch` plugin of srs from a BemaniPatcher page.

    python from_bemanipatcher.py <page.html> <folder for the patch files> <program>...

A page has lists of patches for files by name, often several for one name: one for each version,
or for each way a file was unpacked. Their places are where in a file, or where in memory, as the
file of whoever wrote them had it. For each program given, the list is taken whose places all
have, in that program, the bytes that the list says they have without or with the patch, read
one way or the other. The places are written as where they are in memory, which is the same for
every copy of a build, into `<name of the program>-<time of its build>.json`.

Where in a file something is differs between two copies of a build that were unpacked in two
ways, and so does what a place of a list is in memory. A place that has the bytes of the patch
may be the place of a patch that the file has, or another place that happens to have these
bytes, as zeros do: the two cannot be told apart, and each such patch is named. In a file that
never had a patch, every place has the bytes without it, so such a file is the one to give.

The page is read as text: nothing of it is run.
"""
import json
import os
import re
import struct
import sys


def array_at(text, start):
    """The `[...]` that starts at `start`."""
    depth, quote, at = 0, None, start
    while True:
        c = text[at]
        if quote:
            if c == "\\":
                at += 1
            elif c == quote:
                quote = None
        elif c in "\"'":
            quote = c
        elif c == "[":
            depth += 1
        elif c == "]":
            depth -= 1
            if depth == 0:
                return text[start:at + 1]
        at += 1


def to_json(js):
    """A list as JavaScript has it, with numbers in hex and keys without quotes, as data."""
    js = re.sub(r"//[^\n]*", "", js)
    js = re.sub(r"\b0x([0-9A-Fa-f]+)\b", lambda m: str(int(m.group(1), 16)), js)
    js = re.sub(r"([{,]\s*)([A-Za-z_]\w*)\s*:", r'\1"\2":', js)
    js = re.sub(r",(\s*[\]}])", r"\1", js)
    return json.loads(js)


def lists(page):
    """Each list of a page: the name of its file, what it is called, and its patches."""
    for found in re.finditer(r'new Patcher\(\s*"([^"]+)"\s*,\s*"([^"]*)"\s*,\s*', page):
        try:
            yield found.group(1), found.group(2), to_json(array_at(page, found.end()))
        except (ValueError, IndexError) as why:
            print(f"cannot read the list '{found.group(2)}' of {found.group(1)}: {why}")


class Program:
    def __init__(self, path):
        self.path = path
        self.name = os.path.basename(path)
        self.data = open(path, "rb").read()
        pe = struct.unpack_from("<I", self.data, 0x3C)[0]
        assert self.data[:2] == b"MZ" and self.data[pe:pe + 4] == b"PE\0\0", f"{path} is no program"
        count, = struct.unpack_from("<H", self.data, pe + 6)
        self.timestamp, = struct.unpack_from("<I", self.data, pe + 8)
        optional, = struct.unpack_from("<H", self.data, pe + 20)
        first = pe + 24 + optional
        # Where in memory, how much is in the file, and where.
        self.sections = [struct.unpack_from("<III", self.data, first + n * 40 + 12) for n in range(count)]

    def in_file(self, at):
        for start, size, raw in self.sections:
            if start <= at < start + size:
                return raw + at - start
        return None

    def in_memory(self, offset):
        for start, size, raw in self.sections:
            if raw <= offset < raw + size:
                return start + offset - raw
        return None


def places(program, patches, reading):
    """The plain patches of a list with their places in memory, or None if a place does not fit."""
    out, notes = [], []
    for patch in patches:
        if patch.get("type") or "patches" not in patch:
            notes.append(f"'{patch.get('name', '?')}' is of the type '{patch.get('type')}', which is not taken")
            continue
        spots, there = [], 0
        for place in patch["patches"]:
            offset, at = (place["offset"], program.in_memory(place["offset"])) if reading == "file" \
                else (program.in_file(place["offset"]), place["offset"])
            if offset is None or at is None:
                return None, notes
            has = list(program.data[offset:offset + len(place["off"])])
            if has != place["off"] and has != place["on"]:
                return None, notes
            there += has == place["on"]
            spots.append({
                "dllName": program.name,
                "offset": at,
                "dataDisabled": bytes(place["off"]).hex(),
                "dataEnabled": bytes(place["on"]).hex(),
            })
        out.append({
            "name": patch["name"],
            "description": patch.get("tooltip", ""),
            "caution": patch.get("danger", ""),
            "type": "memory",
            "patches": spots,
        })
        if there:
            notes.append(f"'{patch['name']}' has the bytes of the patch in {there} of its {len(spots)} places: "
                         "the file has the patch, or these are other places")
    return out, notes


def main():
    page_path, folder, programs = sys.argv[1], sys.argv[2], sys.argv[3:]
    page = open(page_path, encoding="utf-8", errors="replace").read()
    all_lists = list(lists(page))
    os.makedirs(folder, exist_ok=True)
    for path in programs:
        program = Program(path)
        fits = None
        for name, label, patches in all_lists:
            if name.lower() != program.name.lower():
                continue
            for reading in ("file", "memory"):
                taken, notes = places(program, patches, reading)
                if taken:
                    fits = fits or (label, reading, taken, notes)
        file = f"{program.name.lower()}-{program.timestamp:08x}.json"
        if not fits:
            print(f"{program.name}: no list of the page fits this file, so there is no {file}")
            continue
        label, reading, taken, notes = fits
        about = {"from": os.path.basename(page_path), "list": label}
        with open(os.path.join(folder, file), "w", encoding="utf-8", newline="\n") as out:
            json.dump([about] + taken, out, ensure_ascii=False, indent=2)
            out.write("\n")
        print(f"{program.name}: {file} with {len(taken)} patches of '{label}', whose places are where in {reading}")
        for line in notes:
            print(f"  {line}")


if __name__ == "__main__":
    main()
