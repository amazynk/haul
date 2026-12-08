#!/usr/bin/env python3
"""Collects `@tr(...)` in the markup and `tr!`/`trn!`/`trc!` in haul-ui into translations/haul-ui-markup.pot,
then merges it into each language's catalog with msgmerge (when installed).

Host messages come along with a `msgctxt` that is their id and the English template as the `msgid`:
each (id, English) row of the table in haul-ipc/src/msg.rs, and each site's reason in
haul-media/data/bulk-policy.toml (id `policy-<site>`, as `haul_media::policy::reason_id` makes it).

From the repository root, run python3 crates/haul-ui-markup/tools/extract.py.
"""
import pathlib
import re
import shutil
import subprocess
import tomllib

CRATE = pathlib.Path(__file__).resolve().parent.parent
ROOT = CRATE.parent.parent
POT = CRATE / "translations" / "haul-ui-markup.pot"
STR = r'"((?:[^"\\]|\\.)*)"'
SLINT = re.compile(r'@tr\(\s*(?:' + STR + r'\s*=>\s*)?' + STR + r'(?:\s*\|\s*' + STR + r'\s*%)?', re.S)
RUST = re.compile(r'\btrn?!\(\s*' + STR + r'(?:\s*,\s*' + STR + r'\s*,)?', re.S)
RUST_CTX = re.compile(r'\btrc!\(\s*' + STR + r'\s*,\s*' + STR + r'\s*\)', re.S)
ENGINE_ROW = re.compile(r'\(\s*"([a-z0-9-]+)"\s*,\s*' + STR + r'\s*,?\s*\)', re.S)
ENGINE_NOTE = "Host message. Keep each {name} placeholder exactly as it is."
POLICY_NOTE = "Why Haul does or doesn't download whole playlists from a site (its terms, summarised)."


def reason_id(site):
    return "-".join(["policy"] + [w.lower() for w in re.split(r"[^A-Za-z0-9]+", site) if w])


def unescape(s):
    return re.sub(r'\\(.)', lambda m: {"n": "\n", "t": "\t"}.get(m.group(1), m.group(1)), s)


def po_quote(s):
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n") + '"'


def collect():
    entries = {}
    sources = [(p, SLINT, True) for p in sorted((CRATE / "ui").rglob("*.slint"))]
    sources += [(p, RUST, False) for p in sorted((ROOT / "crates" / "haul-ui" / "src").rglob("*.rs"))
                if p.name != "i18n.rs"]
    for path, pattern, slint in sources:
        text = path.read_text()
        found = []
        for m in pattern.finditer(text):
            if slint:
                ctx, msgid, plural = m.groups()
                if ctx:
                    raise SystemExit(f"{path}: the markup has no default context; drop `{ctx} =>`")
            else:
                ctx, (msgid, plural) = None, m.groups()
            found.append((m.start(), ctx, msgid, plural))
        if not slint:
            found += [(m.start(), m.group(1), m.group(2), None) for m in RUST_CTX.finditer(text)]
        for start, ctx, msgid, plural in sorted(found):
            msgid, plural = unescape(msgid), plural and unescape(plural)
            line = text.count("\n", 0, start) + 1
            entry = entries.setdefault((ctx, msgid), {"plural": plural, "refs": []})
            entry["plural"] = entry["plural"] or plural
            entry["refs"].append(f"{path.relative_to(ROOT)}:{line}")
    msg_rs = ROOT / "crates" / "haul-ipc" / "src" / "msg.rs"
    table = msg_rs.read_text()
    table = table[table.index("pub const EN:"):]
    table = table[:table.index("\n];")]
    for m in ENGINE_ROW.finditer(table):
        msgid, english = m.group(1), unescape(m.group(2))
        if msgid == "text":
            continue
        entry = entries.setdefault((msgid, english), {"plural": None, "refs": []})
        entry["refs"].append(str(msg_rs.relative_to(ROOT)))
        entry["note"] = ENGINE_NOTE
    policy = ROOT / "crates" / "haul-media" / "data" / "bulk-policy.toml"
    for site in tomllib.loads(policy.read_text())["site"]:
        entry = entries.setdefault((reason_id(site["name"]), site["reason"]), {"plural": None, "refs": []})
        entry["refs"].append(str(policy.relative_to(ROOT)))
        entry["note"] = POLICY_NOTE
    return entries


def write_pot(entries):
    out = [
        '# Haul user interface. See crates/haul-ui-markup/TRANSLATING.md.',
        'msgid ""',
        'msgstr ""',
        '"Project-Id-Version: haul\\n"',
        '"Language-Team: none\\n"',
        '"Last-Translator: Haul contributors\\n"',
        '"PO-Revision-Date: 2026-11-11 00:00+0000\\n"',
        '"MIME-Version: 1.0\\n"',
        '"Content-Type: text/plain; charset=UTF-8\\n"',
        '"Content-Transfer-Encoding: 8bit\\n"',
        '"Plural-Forms: nplurals=2; plural=(n != 1);\\n"',
        "",
    ]
    for (ctx, msgid), e in entries.items():
        if e.get("note"):
            out.append("#. " + e["note"])
        out.append("#: " + " ".join(e["refs"]))
        if ctx:
            out.append("msgctxt " + po_quote(ctx))
        out.append("msgid " + po_quote(msgid))
        if e["plural"]:
            out.append("msgid_plural " + po_quote(e["plural"]))
            out += ['msgstr[0] ""', 'msgstr[1] ""']
        else:
            out.append('msgstr ""')
        out.append("")
    POT.parent.mkdir(parents=True, exist_ok=True)
    POT.write_text("\n".join(out))


def main():
    entries = collect()
    write_pot(entries)
    print(f"{len(entries)} messages -> {POT.relative_to(ROOT)}")
    if not shutil.which("msgmerge"):
        return
    for po in sorted((CRATE / "translations").glob("*/LC_MESSAGES/haul-ui-markup.po")):
        merged = subprocess.check_output(["msgmerge", "--quiet", "--no-fuzzy-matching", po, POT])
        current = subprocess.check_output(["msgattrib", "--no-obsolete", "-"], input=merged)
        subprocess.run(["msgfmt", "--check", "--statistics", "-o", "/dev/null", "-"], input=current, check=True)
        if po.read_bytes() != current:
            po.write_bytes(current)


if __name__ == "__main__":
    main()
