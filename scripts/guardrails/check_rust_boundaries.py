"""Stdlib-only static Rust module dependency and exit-point boundary checker."""
from __future__ import annotations

import argparse
from collections import deque
import datetime
import json
import os
from pathlib import Path
import re
import stat
import sys

ALLOWED_TOP = frozenset({"version", "source_roots", "rules", "baseline_debt"})
ALLOWED_RULE = frozenset({"id", "from", "forbid", "mode", "require_modules_present"})
ALLOWED_DEBT = frozenset({"from", "to", "owner", "reason", "expires_on"})
SKIP_DIRS = frozenset({
    ".git",
    "target",
    "__pycache__",
    ".venv",
    "venv",
    "node_modules",
    "build",
    "dist",
    "vendor",
    ".agent-harness",
})
BLIND_SPOTS = (
    "macro_generated_imports_or_paths",
    "include_macro_external_files",
    "cargo_workspace_external_crate_edges",
    "cross_crate_reexports_and_aliased_proc_exit",
)
_ISO_DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
_MODULE_NAME_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*$")
_RUST_IDENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_STDLIB_ROOTS = frozenset({"std", "core", "alloc"})


def _unique_pairs(pairs):
    out = dict(pairs)
    if len(out) != len(pairs):
        raise ValueError("Duplicate JSON key in boundary rules.")
    return out


def _parse_iso_date(value, label):
    if not isinstance(value, str) or not _ISO_DATE_RE.fullmatch(value):
        raise ValueError(f"Invalid {label} date: {value!r}")
    try:
        return datetime.date.fromisoformat(value)
    except ValueError as exc:
        raise ValueError(f"Invalid {label} date: {value!r}") from exc


def _is_reparse_or_symlink(path):
    try:
        info = path.lstat()
        return stat.S_ISLNK(info.st_mode) or bool(
            getattr(info, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
        )
    except OSError:
        return False


def _is_regular_file(path):
    try:
        info = path.lstat()
        return stat.S_ISREG(info.st_mode) and not (
            getattr(info, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
        )
    except OSError:
        return False


def _validate_module_name(value, label):
    if not isinstance(value, str) or not _MODULE_NAME_RE.fullmatch(value):
        raise ValueError(f"Invalid module identifier for {label}: {value!r}")
    return value


def _matches_prefix(module_name, prefix):
    return module_name == prefix or module_name.startswith(prefix + ".")


def load_rules(raw_bytes):
    text = raw_bytes.decode("utf-8") if isinstance(raw_bytes, (bytes, bytearray)) else raw_bytes
    data = json.loads(text, object_pairs_hook=_unique_pairs)
    if not isinstance(data, dict):
        raise ValueError("Boundary rules must be a JSON object.")
    unknown = sorted(set(data.keys()) - ALLOWED_TOP)
    if unknown:
        raise ValueError(f"Unknown boundary rules field(s): {unknown}")
    if type(data.get("version")) is not int or data["version"] != 1:
        raise ValueError("Boundary rules version must be integer 1.")

    raw_roots = data.get("source_roots", ["src"])
    if not isinstance(raw_roots, list) or not raw_roots:
        raise ValueError("source_roots must be a non-empty list of relative paths.")
    source_roots = []
    for item in raw_roots:
        if not isinstance(item, str) or not item.strip() or "\0" in item:
            raise ValueError(f"Invalid source_root: {item!r}")
        p = Path(item)
        if p.is_absolute() or p.drive or p.root or ".." in p.parts:
            raise ValueError(f"source_root escapes project root: {item!r}")
        source_roots.append(item)

    raw_rules = data.get("rules")
    if not isinstance(raw_rules, list) or not raw_rules:
        raise ValueError("rules must be a non-empty list.")
    seen_ids = set()
    rules = []
    for item in raw_rules:
        if not isinstance(item, dict):
            raise ValueError("Each rule must be a JSON object.")
        if not {"id", "from", "forbid"}.issubset(item.keys()) or set(item.keys()) - ALLOWED_RULE:
            raise ValueError(f"Invalid rule fields: {item!r}")
        rid = item["id"]
        if not isinstance(rid, str) or not rid.strip() or rid in seen_ids:
            raise ValueError(f"Duplicate or empty rule id: {rid!r}")
        seen_ids.add(rid)
        mode = item.get("mode", "transitive")
        if mode not in ("direct", "transitive"):
            raise ValueError(f"Invalid rule mode: {mode!r}")
        req_present = item.get("require_modules_present", True)
        if type(req_present) is not bool:
            raise ValueError("require_modules_present must be a boolean.")
        rules.append({
            "id": rid.strip(),
            "from": _validate_module_name(item["from"], "rule.from"),
            "forbid": _validate_module_name(item["forbid"], "rule.forbid"),
            "mode": mode,
            "require_modules_present": req_present,
        })

    raw_debt = data.get("baseline_debt", [])
    if not isinstance(raw_debt, list):
        raise ValueError("baseline_debt must be a list.")
    baseline_debt = []
    for item in raw_debt:
        if not isinstance(item, dict):
            raise ValueError("Each baseline_debt entry must be a JSON object.")
        if not {"from", "to", "owner", "reason"}.issubset(item.keys()) or set(item.keys()) - ALLOWED_DEBT:
            raise ValueError(f"Invalid baseline_debt fields: {item!r}")
        for req_s in ("owner", "reason"):
            if not isinstance(item[req_s], str) or not item[req_s].strip():
                raise ValueError(f"baseline_debt '{req_s}' must be a non-empty string.")
        entry = {
            "from": _validate_module_name(item["from"], "baseline_debt.from"),
            "to": _validate_module_name(item["to"], "baseline_debt.to"),
            "owner": item["owner"].strip(),
            "reason": item["reason"].strip(),
        }
        if "expires_on" in item:
            _parse_iso_date(item["expires_on"], "expires_on")
            entry["expires_on"] = item["expires_on"]
        baseline_debt.append(entry)

    return {
        "version": 1,
        "source_roots": source_roots,
        "rules": rules,
        "baseline_debt": baseline_debt,
    }


def _resolve_confined_source_root(root, rel_str):
    p = Path(rel_str)
    cur = root
    if _is_reparse_or_symlink(cur):
        return None
    for part in p.parts:
        if part == ".":
            continue
        cur = cur / part
        if _is_reparse_or_symlink(cur):
            return None
    if not cur.exists() or not cur.is_dir():
        return None
    resolved = cur.resolve()
    if not resolved.is_relative_to(root):
        return None
    return resolved


def _discover_rust_modules(root, source_roots):
    modules = {}
    incomplete = []
    for rel_str in source_roots:
        src_root = _resolve_confined_source_root(root, rel_str)
        if src_root is None:
            incomplete.append(f"missing_or_invalid_source_root:{rel_str}")
            continue
        for cur_dir_str, dirnames, filenames in os.walk(src_root, followlinks=False):
            cur_dir = Path(cur_dir_str)
            kept = []
            for dname in sorted(dirnames):
                if dname in SKIP_DIRS or dname.startswith("."):
                    continue
                dpath = cur_dir / dname
                if _is_reparse_or_symlink(dpath):
                    continue
                kept.append(dname)
            dirnames[:] = kept
            for fname in sorted(filenames):
                if not fname.endswith(".rs"):
                    continue
                fpath = cur_dir / fname
                if _is_reparse_or_symlink(fpath) or not _is_regular_file(fpath):
                    continue
                rel_parts = fpath.relative_to(src_root).parts
                if rel_parts == ("main.rs",):
                    mod_parts = ("main",)
                    is_crate_root = True
                elif rel_parts == ("lib.rs",):
                    mod_parts = ("lib",)
                    is_crate_root = True
                elif fname == "mod.rs":
                    if len(rel_parts) == 1:
                        continue
                    mod_parts = rel_parts[:-1]
                    is_crate_root = False
                else:
                    mod_parts = (*rel_parts[:-1], fpath.stem)
                    is_crate_root = False
                if not mod_parts or not all(_RUST_IDENT_RE.fullmatch(part) for part in mod_parts):
                    continue
                mod_name = ".".join(mod_parts)
                modules[mod_name] = {
                    "path": fpath,
                    "rel_path": fpath.relative_to(root).as_posix(),
                    "parts": list(mod_parts),
                    "is_crate_root": is_crate_root,
                }
    if not modules and not incomplete:
        incomplete.append("no_rust_modules_scanned")
    return modules, incomplete


def _longest_known_module(dotted, known_modules):
    if not dotted:
        return None
    parts = dotted.split(".")
    for idx in range(len(parts), 0, -1):
        cand = ".".join(parts[:idx])
        if cand in known_modules:
            return cand
    return None


def _is_ident_char(ch):
    return ch.isalnum() or ch == "_"


def _match_raw_string(source, i):
    """If source[i:] starts a Rust raw string (r#\"...\"#, br\"...\", cr#\"...\"#), return closing index after end quote+hashes."""
    n = len(source)
    if i > 0 and _is_ident_char(source[i - 1]):
        return None
    j = i
    if source[j] in ("b", "c"):
        if j + 1 >= n or source[j + 1] != "r":
            return None
        j += 2
    elif source[j] == "r":
        j += 1
    else:
        return None

    hashes = 0
    while j < n and source[j] == "#":
        hashes += 1
        j += 1
    if j >= n or source[j] != '"':
        return None
    j += 1  # consume opening '"'

    closing = '"' + ("#" * hashes)
    end = source.find(closing, j)
    if end == -1:
        return n
    return end + len(closing)


def _match_char_literal(source, i):
    """If source[i:] starts a Rust char or byte-char literal ('a', b'a', '\\'', '\\u{1F}'), return end index, else None."""
    n = len(source)
    if source[i] == "b":
        if i > 0 and _is_ident_char(source[i - 1]):
            return None
        if i + 1 >= n or source[i + 1] != "'":
            return None
        q = i + 1
    elif source[i] == "'":
        q = i
    else:
        return None

    j = q + 1
    if j >= n or source[j] in ("\n", "\r", "'"):
        return None
    if source[j] == "\\":
        j += 1
        if j >= n or source[j] in ("\n", "\r"):
            return None
        if source[j] == "x":
            if j + 3 < n and all(c in "0123456789abcdefABCDEF" for c in source[j + 1 : j + 3]) and source[j + 3] == "'":
                return j + 4
            return None
        if source[j] == "u" and j + 1 < n and source[j + 1] == "{":
            k = j + 2
            while k < n and source[k] in "0123456789abcdefABCDEF_":
                k += 1
            if k < n and source[k] == "}" and k + 1 < n and source[k + 1] == "'":
                return k + 2
            return None
        if j + 1 < n and source[j + 1] == "'":
            return j + 2
        return None

    if j + 1 < n and source[j + 1] == "'":
        return j + 2
    return None


def _strip_comments_and_literals(source):
    """Strip Rust comments (including nested block comments), strings, raw strings, and char literals while preserving newlines."""
    n = len(source)
    out = []
    i = 0
    while i < n:
        ch = source[i]
        # Line comment
        if ch == "/" and i + 1 < n and source[i + 1] == "/":
            i += 2
            out.append("  ")
            while i < n and source[i] != "\n":
                out.append(" ")
                i += 1
            continue
        # Nested block comment
        if ch == "/" and i + 1 < n and source[i + 1] == "*":
            depth = 1
            i += 2
            out.append("  ")
            while i < n and depth > 0:
                if source[i] == "/" and i + 1 < n and source[i + 1] == "*":
                    depth += 1
                    out.append("  ")
                    i += 2
                elif source[i] == "*" and i + 1 < n and source[i + 1] == "/":
                    depth -= 1
                    out.append("  ")
                    i += 2
                else:
                    out.append("\n" if source[i] == "\n" else " ")
                    i += 1
            continue
        # Raw string: r#"..."#, br#"..."#, cr#"..."#
        if ch in ("r", "b", "c"):
            raw_end = _match_raw_string(source, i)
            if raw_end is not None:
                for k in range(i, raw_end):
                    out.append("\n" if source[k] == "\n" else " ")
                i = raw_end
                continue
        # Standard / byte / c-string literal
        if ch == '"' or (
            ch in ("b", "c")
            and i + 1 < n
            and source[i + 1] == '"'
            and (i == 0 or not _is_ident_char(source[i - 1]))
        ):
            if ch != '"':
                out.append(" ")
                i += 1
            out.append(" ")
            i += 1
            while i < n:
                c = source[i]
                if c == "\\":
                    out.append(" ")
                    i += 1
                    if i < n:
                        out.append("\n" if source[i] == "\n" else " ")
                        i += 1
                elif c == '"':
                    out.append(" ")
                    i += 1
                    break
                else:
                    out.append("\n" if c == "\n" else " ")
                    i += 1
            continue
        # Char / byte-char literal (leaves lifetimes like 'a or 'static intact)
        if ch in ("'", "b"):
            char_end = _match_char_literal(source, i)
            if char_end is not None:
                for k in range(i, char_end):
                    out.append(" ")
                i = char_end
                continue

        out.append(ch)
        i += 1
    return "".join(out)


_CFG_TEST_ATTR_RE = re.compile(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]")


def _consume_balanced_brackets(text, start_idx, open_ch, close_ch):
    """Consume from start_idx (at open_ch) to matching close_ch, returning index after close_ch."""
    n = len(text)
    depth = 0
    i = start_idx
    while i < n:
        if text[i] == open_ch:
            depth += 1
        elif text[i] == close_ch:
            depth -= 1
            if depth == 0:
                return i + 1
        i += 1
    return n


def _strip_cfg_test_items(code):
    """Blank out items annotated with #[cfg(test)] (including stacked attributes) while preserving newlines."""
    chars = list(code)
    n = len(chars)

    def _blank_span(start, end):
        for idx in range(start, min(end, n)):
            if chars[idx] != "\n":
                chars[idx] = " "

    pos = 0
    while pos < n:
        current = "".join(chars)
        m = _CFG_TEST_ATTR_RE.search(current, pos)
        if not m:
            break
        start_attr = m.start()
        i = m.end()
        _blank_span(start_attr, i)

        # Skip any stacked outer attributes (#[...]) belonging to the same item
        while True:
            while i < n and chars[i].isspace():
                i += 1
            if i + 1 < n and chars[i] == "#" and chars[i + 1] == "[":
                end_attr = _consume_balanced_brackets(current, i + 1, "[", "]")
                _blank_span(i, end_attr)
                i = end_attr
            else:
                break

        # Blank the annotated item until ';' at brace_depth == 0 or matching '}'
        brace_depth = 0
        while i < n:
            ch = chars[i]
            if ch == "{":
                brace_depth += 1
                _blank_span(i, i + 1)
                i += 1
            elif ch == "}":
                _blank_span(i, i + 1)
                i += 1
                if brace_depth > 0:
                    brace_depth -= 1
                    if brace_depth == 0:
                        break
            elif ch == ";" and brace_depth == 0:
                _blank_span(i, i + 1)
                i += 1
                break
            else:
                _blank_span(i, i + 1)
                i += 1
        pos = i

    return "".join(chars)


def _strip_rust_production_code(source):
    return _strip_cfg_test_items(_strip_comments_and_literals(source))


def _tokenize_use_tree(stmt):
    tokens = []
    n = len(stmt)
    i = 0
    while i < n:
        ch = stmt[i]
        if ch.isspace():
            i += 1
        elif ch == ":" and i + 1 < n and stmt[i + 1] == ":":
            tokens.append("::")
            i += 2
        elif ch in "{},;*":
            tokens.append(ch)
            i += 1
        elif ch.isalpha() or ch == "_":
            j = i + 1
            while j < n and _is_ident_char(stmt[j]):
                j += 1
            tokens.append(stmt[i:j])
            i = j
        else:
            tokens.append(ch)
            i += 1
    return tokens


def _parse_use_tokens(tokens):
    """Expand a tokenized Rust `use ...;` tree (after `use`) into a list of segment lists."""
    idx = 0
    n = len(tokens)
    results = []

    def parse_tree(prefix):
        nonlocal idx
        if idx >= n:
            return
        if tokens[idx] == "{":
            idx += 1
            while idx < n and tokens[idx] != "}":
                if tokens[idx] == ",":
                    idx += 1
                    continue
                parse_tree(prefix)
                if idx < n and tokens[idx] == ",":
                    idx += 1
            if idx < n and tokens[idx] == "}":
                idx += 1
            return

        segs = list(prefix)
        if idx < n and tokens[idx] == "::":
            idx += 1
        if idx < n and tokens[idx] == "*":
            idx += 1
            results.append(segs)
            return
        if idx < n and _RUST_IDENT_RE.fullmatch(tokens[idx]):
            segs.append(tokens[idx])
            idx += 1
        else:
            return

        while idx + 1 < n and tokens[idx] == "::":
            nxt = tokens[idx + 1]
            if nxt == "{" or nxt == "*":
                break
            if _RUST_IDENT_RE.fullmatch(nxt):
                segs.append(nxt)
                idx += 2
            else:
                break

        if idx < n and tokens[idx] == "::":
            idx += 1
            if idx < n and tokens[idx] == "{":
                parse_tree(segs)
                return
            if idx < n and tokens[idx] == "*":
                idx += 1
                results.append(segs)
                return

        if idx < n and tokens[idx] == "as":
            idx += 1
            if idx < n and (_RUST_IDENT_RE.fullmatch(tokens[idx]) or tokens[idx] == "_"):
                idx += 1

        results.append(segs)

    parse_tree([])
    return results


def _resolve_rust_path_segments(segs, mod_scope, crate_name, known, rel_path, lineno, incomplete):
    if not segs:
        return None
    head = segs[0]
    if head == "crate" or (crate_name and head == crate_name):
        target_parts = segs[1:]
    elif head == "self":
        target_parts = list(mod_scope) + segs[1:]
    elif head == "super":
        super_count = 0
        while super_count < len(segs) and segs[super_count] == "super":
            super_count += 1
        if super_count > len(mod_scope):
            incomplete.append(f"relative_import_escapes_root:{rel_path}:{lineno}")
            return None
        target_parts = list(mod_scope[: len(mod_scope) - super_count]) + segs[super_count:]
    elif head in _STDLIB_ROOTS:
        return None
    else:
        # Rust 2018+ module-relative import (e.g., `use cli::Args;` from crate root or `use sub::X;` from parent mod)
        cand_parts = list(mod_scope) + segs
        cand_parts = [p for p in cand_parts if p != "self"]
        if not cand_parts:
            return None
        # Only resolve bare paths if the first segment directly enters a known module under mod_scope
        first_cand = ".".join([*mod_scope, head]) if mod_scope else head
        if first_cand in known or any(m.startswith(first_cand + ".") for m in known):
            return _longest_known_module(".".join(cand_parts), known)
        return None

    while target_parts and target_parts[-1] == "self":
        target_parts = target_parts[:-1]
    if not target_parts or any(p in ("self", "super") for p in target_parts):
        return None
    return _longest_known_module(".".join(target_parts), known)


_INLINE_MOD_OPEN_RE = re.compile(r"\bmod\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{")
_USE_KW_RE = re.compile(r"(?<![A-Za-z0-9_])use(?![A-Za-z0-9_])")
_PROC_EXIT_CALL_RE = re.compile(r"(?:::)?(?:std::)?process::exit\b")
_PROC_EXIT_USE_RE = re.compile(
    r"(?<![A-Za-z0-9_])use\s+(?:::)?std::process(?:::\{[^}]*\bexit\b[^}]*\}|::exit\b|::\*)"
)


def _line_number_at(text, offset):
    return text.count("\n", 0, offset) + 1


def _scan_inline_mod_scopes(code, base_scope):
    """Return sorted (offset, scope_tuple) events tracking inline `mod name { ... }` scopes."""
    n = len(code)
    events = [(0, tuple(base_scope))]
    cur_scope = list(base_scope)
    scopes = []
    brace_depth = 0
    pending_mod = None
    i = 0
    while i < n:
        if pending_mod is None and code[i] == "m":
            m = _INLINE_MOD_OPEN_RE.match(code, i)
            if m and (i == 0 or not _is_ident_char(code[i - 1])):
                pending_mod = (m.end() - 1, m.group(1))
                i = m.end() - 1
                continue
        ch = code[i]
        if ch == "{":
            brace_depth += 1
            pushed_name = pending_mod[1] if pending_mod and pending_mod[0] == i else None
            pending_mod = None
            scopes.append((brace_depth, pushed_name))
            if pushed_name is not None:
                cur_scope.append(pushed_name)
                events.append((i, tuple(cur_scope)))
        elif ch == "}":
            if scopes and scopes[-1][0] == brace_depth:
                _, popped_name = scopes.pop()
                if popped_name is not None and cur_scope:
                    cur_scope.pop()
                    events.append((i + 1, tuple(cur_scope)))
            if brace_depth > 0:
                brace_depth -= 1
        i += 1
    return events


def _scope_at_offset(events, offset):
    lo, hi = 0, len(events) - 1
    while lo < hi:
        mid = (lo + hi + 1) // 2
        if events[mid][0] <= offset:
            lo = mid
        else:
            hi = mid - 1
    return events[lo][1]


def _extract_rust_graph(modules, *, crate_name="kcli", allowed_exit_roots=None):
    known = set(modules.keys())
    adj = {mod: set() for mod in known}
    edge_evidence = {}
    incomplete = []
    process_exit_violations = []

    inline_path_re = re.compile(
        r"(?<![A-Za-z0-9_:])((?:crate|self|super|"
        + re.escape(crate_name)
        + r")(?:::(?:super|self|[A-Za-z_][A-Za-z0-9_]*))+)"
    )

    def _record_edge(src_mod, dst_mod, rel_path, lineno):
        if not dst_mod or dst_mod == src_mod:
            return
        adj[src_mod].add(dst_mod)
        key = (src_mod, dst_mod)
        if key not in edge_evidence:
            edge_evidence[key] = {"from": src_mod, "to": dst_mod, "file": rel_path, "line": lineno}

    for mod_name in sorted(modules):
        meta = modules[mod_name]
        fpath = meta["path"]
        rel_path = meta["rel_path"]
        try:
            source = fpath.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as exc:
            incomplete.append(f"unreadable_source:{rel_path}:{exc}")
            continue

        stripped = _strip_rust_production_code(source)
        base_scope = [] if meta["is_crate_root"] else list(meta["parts"])
        scope_events = _scan_inline_mod_scopes(stripped, base_scope)

        # 1. Extract `use ...;` statements (skipping Rust 2024 `use<...>` captures)
        use_spans = []
        pos = 0
        n = len(stripped)
        while pos < n:
            m = _USE_KW_RE.search(stripped, pos)
            if not m:
                break
            after_kw = m.end()
            while after_kw < n and stripped[after_kw].isspace():
                after_kw += 1
            if after_kw < n and stripped[after_kw] == "<":
                pos = after_kw + 1
                continue
            semi = stripped.find(";", after_kw)
            if semi == -1:
                break
            lineno = _line_number_at(stripped, m.start())
            mod_scope = _scope_at_offset(scope_events, m.start())
            stmt_body = stripped[after_kw:semi]
            tokens = _tokenize_use_tree(stmt_body)
            for segs in _parse_use_tokens(tokens):
                dst = _resolve_rust_path_segments(
                    segs, mod_scope, crate_name, known, rel_path, lineno, incomplete
                )
                _record_edge(mod_name, dst, rel_path, lineno)
            use_spans.append((m.start(), semi + 1))
            pos = semi + 1

        # 2. Scan inline qualified paths outside `use` statements
        for m in inline_path_re.finditer(stripped):
            offset = m.start(1)
            if any(s <= offset < e for s, e in use_spans):
                continue
            lineno = _line_number_at(stripped, offset)
            mod_scope = _scope_at_offset(scope_events, offset)
            segs = m.group(1).split("::")
            dst = _resolve_rust_path_segments(
                segs, mod_scope, crate_name, known, rel_path, lineno, incomplete
            )
            _record_edge(mod_name, dst, rel_path, lineno)

        # 3. Check forbidden `process::exit` outside allowed top-level modules
        if allowed_exit_roots is not None:
            top_mod = meta["parts"][0]
            if top_mod not in allowed_exit_roots:
                hit_line = None
                for m in _PROC_EXIT_CALL_RE.finditer(stripped):
                    hit_line = _line_number_at(stripped, m.start())
                    break
                if hit_line is None:
                    for m in _PROC_EXIT_USE_RE.finditer(stripped):
                        hit_line = _line_number_at(stripped, m.start())
                        break
                if hit_line is not None:
                    process_exit_violations.append({
                        "rule_id": "forbid-process-exit",
                        "mode": "direct",
                        "path": [mod_name, "std.process.exit"],
                        "edges": [
                            {
                                "from": mod_name,
                                "to": "std.process.exit",
                                "file": rel_path,
                                "line": hit_line,
                            }
                        ],
                    })

    return adj, edge_evidence, incomplete, process_exit_violations


def _shortest_path(adj, start, forbid_set):
    queue = deque([[start]])
    visited = {start}
    while queue:
        path = queue.popleft()
        cur = path[-1]
        for nxt in sorted(adj.get(cur, ())):
            if nxt in forbid_set:
                return [*path, nxt]
            if nxt not in visited:
                visited.add(nxt)
                queue.append([*path, nxt])
    return None


def check_boundaries(
    root,
    rules_cfg,
    *,
    crate_name="kcli",
    forbid_process_exit_outside=None,
    as_of=None,
):
    target_root = Path(root).resolve(strict=True)
    if not target_root.is_dir():
        raise ValueError("Project root must be an existing directory.")
    today = _parse_iso_date(as_of, "as_of") if as_of is not None else datetime.date.today()

    allowed_exit_roots = None
    if forbid_process_exit_outside is not None:
        if isinstance(forbid_process_exit_outside, str):
            allowed_exit_roots = {s.strip() for s in forbid_process_exit_outside.split(",") if s.strip()}
        else:
            allowed_exit_roots = {str(s).strip() for s in forbid_process_exit_outside if str(s).strip()}

    modules, disc_incomplete = _discover_rust_modules(target_root, rules_cfg["source_roots"])
    adj, edge_evidence, parse_incomplete, exit_violations = _extract_rust_graph(
        modules,
        crate_name=crate_name,
        allowed_exit_roots=allowed_exit_roots,
    )
    incomplete = sorted(set(disc_incomplete + parse_incomplete))

    active_debt_by_edge = {}
    expired_debt = []
    for debt in rules_cfg["baseline_debt"]:
        exp = debt.get("expires_on")
        if exp is not None and _parse_iso_date(exp, "expires_on") < today:
            expired_debt.append(dict(debt))
            continue
        active_debt_by_edge.setdefault((debt["from"], debt["to"]), []).append(debt)

    non_debt_adj = {}
    baselined_debt_used = []
    for src in sorted(adj):
        kept_dsts = set()
        for dst in sorted(adj[src]):
            key = (src, dst)
            if key in active_debt_by_edge:
                for debt in active_debt_by_edge[key]:
                    baselined_debt_used.append({
                        **debt,
                        "file": edge_evidence[key]["file"],
                        "line": edge_evidence[key]["line"],
                    })
            else:
                kept_dsts.add(dst)
        non_debt_adj[src] = kept_dsts

    all_modules = sorted(modules.keys())
    violations = list(exit_violations)
    for rule in rules_cfg["rules"]:
        from_mods = [m for m in all_modules if _matches_prefix(m, rule["from"])]
        forbid_mods = [m for m in all_modules if _matches_prefix(m, rule["forbid"])]
        if rule["require_modules_present"]:
            if not from_mods:
                incomplete.append(f"missing_module:{rule['id']}:from:{rule['from']}")
            if not forbid_mods:
                incomplete.append(f"missing_module:{rule['id']}:forbid:{rule['forbid']}")
        forbid_set = set(forbid_mods)
        if not from_mods or not forbid_set:
            continue
        if rule["mode"] == "direct":
            for src in from_mods:
                for dst in sorted(non_debt_adj.get(src, ())):
                    if dst in forbid_set:
                        violations.append({
                            "rule_id": rule["id"],
                            "mode": "direct",
                            "path": [src, dst],
                            "edges": [edge_evidence[(src, dst)]],
                        })
        else:
            for src in from_mods:
                path = _shortest_path(non_debt_adj, src, forbid_set)
                if path:
                    edges = [edge_evidence[(path[i], path[i + 1])] for i in range(len(path) - 1)]
                    violations.append({
                        "rule_id": rule["id"],
                        "mode": "transitive",
                        "path": path,
                        "edges": edges,
                    })

    incomplete = sorted(set(incomplete))
    if incomplete:
        status = "INCOMPLETE"
    elif violations or expired_debt:
        status = "FAIL"
    else:
        status = "PASS"

    return {
        "version": 1,
        "status": status,
        "modules_scanned": len(modules),
        "edges_scanned": len(edge_evidence),
        "violations": violations,
        "baselined_debt_used": baselined_debt_used,
        "expired_debt": expired_debt,
        "incomplete_reasons": incomplete,
        "blind_spots": list(BLIND_SPOTS),
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path.cwd(), help="Project root directory")
    parser.add_argument("--rules", type=Path, required=True, help="Boundary rules JSON path")
    parser.add_argument("--crate-name", default="kcli", help="Crate name used in absolute path imports")
    parser.add_argument(
        "--forbid-process-exit-outside",
        default=None,
        help="Comma-separated top-level module names allowed to call process::exit",
    )
    parser.add_argument("--as-of", help="Reference ISO date (YYYY-MM-DD) for baseline_debt expiry")
    args = parser.parse_args(argv)

    try:
        rules_cfg = load_rules(args.rules.read_bytes())
        report = check_boundaries(
            args.root,
            rules_cfg,
            crate_name=args.crate_name,
            forbid_process_exit_outside=args.forbid_process_exit_outside,
            as_of=args.as_of,
        )
    except (OSError, ValueError) as exc:
        report = {
            "version": 1,
            "status": "INCOMPLETE",
            "modules_scanned": 0,
            "edges_scanned": 0,
            "violations": [],
            "baselined_debt_used": [],
            "expired_debt": [],
            "incomplete_reasons": [str(exc)],
            "blind_spots": list(BLIND_SPOTS),
        }
        print(f"rust-boundary: {exc}", file=sys.stderr)
        print(json.dumps(report, indent=2))
        return 2

    for viol in report["violations"]:
        print(f"[{viol['rule_id']}] Unexpected dependency: {' -> '.join(viol['path'])}", file=sys.stderr)
    for exp in report["expired_debt"]:
        print(f"[expired_debt] {exp['from']} -> {exp['to']} expired on {exp['expires_on']}", file=sys.stderr)
    for inc in report["incomplete_reasons"]:
        print(f"[incomplete] {inc}", file=sys.stderr)

    print(json.dumps(report, indent=2))
    return {"PASS": 0, "FAIL": 1, "INCOMPLETE": 2}[report["status"]]


if __name__ == "__main__":
    sys.exit(main())
