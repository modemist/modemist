#!/usr/bin/env python3
"""Checks the page's translations (web/index.html, <script id="i18n">).

The page is written in Chinese; `en` turns it into English. The backend
(setup wizard, risk rules, module profiles) writes English; `zh` turns that
into Chinese. Both are exact strings, plus patterns where "{0}", "{1}" stand
for values (`en_pat`, `zh_pat`).

    python3 web/i18n-check.py            # what is missing
    python3 web/i18n-check.py --stub     # missing entries as JSON to fill in

Run it from the repository root after changing words in the page or in the
backend messages listed in BACKEND below.
"""
import glob
import json
import re
import sys

ROOT = __file__.rsplit("/web/", 1)[0] if "/web/" in __file__ else "."
PAGE = f"{ROOT}/web/index.html"
CJK = re.compile(r"[　-鿿＀-￯]")

# Backend text the page shows (translated to Chinese with `zh`).
BACKEND = ["crates/host/src/setup/check.rs", "crates/host/src/setup/apply.rs", "crates/at/src/guard.rs"]
IGNORE = re.compile(r"^(AT|\+|/|#|\^|\\|[A-Za-z_]+::|https?:)|\{name\}|serializ|^[a-z_.]+$")
# Page strings only compared in code, never shown.
PAGE_IGNORE = {"要"}


def js_strings(src):
    """String literals of a JS source: (kind, text) with kind "s" for plain
    strings and "t" for templates, whose ${...} become {0}, {1}, ..."""
    out, i, n = [], 0, len(src)
    prev = ""  # last significant code char, to tell a regex from a division

    def template(i):
        parts, k, buf = [], 0, ""
        i += 1
        while i < n:
            c = src[i]
            if c == "\\":
                buf += src[i:i + 2]
                i += 2
            elif c == "`":
                return buf, i + 1
            elif c == "$" and src[i + 1:i + 2] == "{":
                j, depth = i + 2, 1
                start = j
                while depth:
                    ch = src[j]
                    if ch in "\"'`":
                        j = skip(j)
                        continue
                    depth += ch == "{"
                    depth -= ch == "}"
                    j += 1
                inner = src[start:j - 1]
                out.extend(js_strings(inner))
                buf += "{%d}" % k
                k += 1
                i = j
            else:
                buf += c
                i += 1
        raise ValueError("unterminated template")

    def skip(j):
        q = src[j]
        if q == "`":
            return template(j)[1]
        j += 1
        while src[j] != q:
            j += 2 if src[j] == "\\" else 1
        return j + 1

    while i < n:
        c = src[i]
        if c in "\"'":
            j = skip(i)
            out.append(("s", json.loads('"' + src[i + 1:j - 1].replace('\\\'', "'") + '"') if c == '"' else src[i + 1:j - 1]))
            i, prev = j, "a"
        elif c == "`":
            text, j = template(i)
            out.append(("t" if re.search(r"\{\d+\}", text) else "s", text))
            i, prev = j, "a"
        elif src.startswith("//", i):
            i = src.find("\n", i)
            i = n if i < 0 else i
        elif src.startswith("/*", i):
            i = src.find("*/", i) + 2
        elif c == "/" and prev in "(,=:[!&|?{};+-*%<>~^" + "\n" or (c == "/" and prev == ""):
            j = i + 1
            cls = False
            while src[j] != "/" or cls:
                if src[j] == "\\":
                    j += 1
                elif src[j] == "[":
                    cls = True
                elif src[j] == "]":
                    cls = False
                j += 1
            j += 1
            while j < n and src[j].isalpha():
                j += 1
            i, prev = j, "a"
        else:
            if not c.isspace():
                prev = c if not (c.isalnum() or c in "_$.") else "a"
                # keywords after which a / starts a regex
                m = re.match(r"(return|typeof|case|in|of)\b", src[i:i + 7])
                if m and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] in "_$.")):
                    i += len(m.group(1))
                    prev = "("
                    continue
            i += 1
    return out


def page_parts():
    html = open(PAGE, encoding="utf-8").read()
    m = re.search(r'<script id="i18n" type="application/json">(.*?)</script>', html, re.S)
    dicts = json.loads(m.group(1)) if m else {"en": {}, "en_pat": {}, "zh": {}, "zh_pat": {}}
    scripts = re.findall(r"<script>(.*?)</script>", html, re.S)
    return dicts, "\n".join(scripts), html


def page_words(js, html):
    exact, pats = set(), set()
    for kind, s in js_strings(js):
        s = s.strip()
        if not CJK.search(s) or s in PAGE_IGNORE:
            continue
        (pats if kind == "t" else exact).add(s)
    body = re.sub(r"<script.*?</script>", "", html[html.find("<body"):], flags=re.S)
    for t in re.findall(r">([^<>]*[　-鿿][^<>]*)<", body):
        exact.add(t.strip())
    return exact, pats


def compiled(pats):
    """The page's patterns as it compiles them (see patterns() in the page)."""
    out = []
    for k in pats:
        bits = re.split(r"\{(\d+)\}", k)
        out.append(re.compile("^" + "".join("(.*?)" if i % 2 else re.escape(b) for i, b in enumerate(bits)) + "$", re.S))
    return out


def known(s, dict_, pats, split=False):
    if s in dict_ or any(p.match(s) for p in pats):
        return True
    # the page also translates "a · b" and "a、b" part by part (see tx())
    return split and any(sep in s and all(not CJK.search(x) or known(x.strip(), dict_, pats, True) for x in s.split(sep)) for sep in (" · ", "、"))


def rust_strings(src):
    """Plain and raw string literals of Rust source outside #[cfg(test)]."""
    src = src.split("#[cfg(test)]")[0]
    src = re.sub(r"(?m)^\s*//.*$", "", src)
    out = re.findall(r'r#"(.*?)"#', src, re.S)
    src = re.sub(r'r#".*?"#', '""', src, flags=re.S)
    out += [s.encode().decode("unicode_escape") if "\\" in s else s for s in re.findall(r'"((?:[^"\\]|\\.)*)"', src)]
    return out


def backend_words():
    exact, pats = set(), set()
    for f in BACKEND:
        for s in rust_strings(open(f"{ROOT}/{f}", encoding="utf-8").read()):
            words = re.findall(r"[A-Za-z]{2,}", s)
            if len(words) < 3 or IGNORE.search(s):
                continue
            if re.search(r"\{[^}]*\}", s):
                k = 0

                def num(_m):
                    nonlocal k
                    k += 1
                    return "{%d}" % (k - 1)
                pats.add(re.sub(r"\{[^}]*\}", num, s.replace("{{", "\x00").replace("}}", "\x01")).replace("\x00", "{").replace("\x01", "}"))
            else:
                exact.add(s)
    for f in glob.glob(f"{ROOT}/profiles/**/*.yaml", recursive=True):
        if f.endswith(".test.yaml"):
            continue
        for m in re.finditer(r"^\s*(doc|reason):\s*(.+?)\s*$", open(f, encoding="utf-8").read(), re.M):
            v = m.group(2).rstrip("}").strip()
            if v[:1] in "\"'":
                v = v[1:-1]
            exact.add(v)
    return exact, pats


def sentences(s):
    """The page translates backend text sentence by sentence (see bt())."""
    return [x.strip() for x in re.split(r"(?<=[.!?;])\s+(?=[A-Z(`\"])|^\s*·\s*|\s+·\s+", s) if x and x.strip()]


def main():
    dicts, js, html = page_parts()
    exact, pats = page_words(js, html)
    enp = compiled(dicts["en_pat"])
    miss = {"en": sorted(s for s in exact if not known(s, dicts["en"], enp, True)),
            "en_pat": sorted(s for s in pats if s not in dicts["en_pat"])}
    bex, bpat = backend_words()
    zh, zp = dicts["zh"], dicts["zh_pat"]
    zhp = compiled(zp)
    miss["zh"] = sorted({x for s in bex if not known(s, zh, zhp) for x in sentences(s) if not known(x, zh, zhp)})
    miss["zh_pat"] = sorted({x for s in bpat if s not in zp for x in sentences(s) if x not in zp and x not in zh})
    unused = {"en": sorted(set(dicts["en"]) - exact), "en_pat": sorted(set(dicts["en_pat"]) - pats)}
    if "--stub" in sys.argv:
        print(json.dumps({k: {s: "" for s in v} for k, v in miss.items()}, ensure_ascii=False, indent=1))
        return
    total = 0
    for k, v in miss.items():
        if v:
            print(f"missing in {k} ({len(v)}):")
            for s in v:
                print("   ", s)
            total += len(v)
    for k, v in unused.items():
        if v:
            print(f"not used any more in {k} ({len(v)}): " + " | ".join(v[:20]))
    print("ok" if not total else f"{total} missing")
    sys.exit(1 if total else 0)


if __name__ == "__main__":
    main()
