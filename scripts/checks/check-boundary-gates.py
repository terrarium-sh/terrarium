#!/usr/bin/env python3
"""Check a `make kani` log and the boundary gate record against the derived gates; print the tally."""
import collections
import json
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[2]
RECORD = Path(__file__).with_name("boundary-gates.json")
AUTHORITY = Path(__file__).with_name("component-authority.json")
BACKENDS = ROOT / "crates/terra-hypervisor/src"
# Rust's `target_arch` names; a backend is `<hypervisor>/<arch>.rs` or `<hypervisor>/<arch>/mod.rs`.
ARCHES = (
    "x86", "x86_64", "arm", "aarch64", "riscv32", "riscv64", "loongarch64",
    "powerpc", "powerpc64", "s390x", "mips", "mips64", "wasm32", "wasm64",
)
# Keys the `…_is_a_recorded_boundary_gate` and `symlink_requests_are_a_recorded_boundary_gate` unit tests derive and pin in both directions.
TESTED_PREFIXES = (
    "exit:",
    "message:files/",
    "message:network/",
    "message:session/",
    "message:symlink-broker/",
    "message:supervisor/",
    "host:",
)
# docs/todo.md tracks flipping this to False.
ALLOWS_UNPROVED = True
# A test name of four or more words, as trusted reasons cite them.
CITED_TEST = re.compile(r"\b[a-z][a-z0-9]*(?:_[a-z0-9]+){3,}\b")
RUST_SOURCES = ("crates/*/src/**/*.rs", "crates/*/tests/**/*.rs", "components/*/src/**/*.rs")
# Kani appends `(N unreachable)` or other notes after the counts.
COVER_SUMMARY = re.compile(r"\*\* (\d+) of (\d+) cover properties satisfied")


def derived_keys(authority, backends):
    imports = {
        f"{interface}#{function}"
        for interfaces in authority.values()
        for interface, functions in interfaces.items()
        for function in functions
    }
    decoders = {
        f"exit-decode:{hypervisor.name}/{arch}"
        for hypervisor in backends.iterdir()
        if hypervisor.is_dir()
        for arch in ARCHES
        if (hypervisor / f"{arch}.rs").is_file() or (hypervisor / arch / "mod.rs").is_file()
    }
    return imports | decoders


def harness_results(log):
    """Each harness's (verified, every cover satisfied or None without a cover summary), and the
    log's problems: a failed run, a harness with no verdict (a crash or a truncated log) and a
    harness checked twice."""
    results, problems, harness, covers_ok = {}, [], None, None
    for line in log.splitlines() + ["Checking harness <end of log>..."]:
        if line.startswith("Checking harness "):
            if harness:
                problems.append(f"{harness}: no verification result")
            harness, covers_ok = line.removeprefix("Checking harness ").removesuffix("..."), None
            if harness in results:
                problems.append(f"{harness}: checked more than once")
        elif harness and (summary := COVER_SUMMARY.search(line)):
            satisfied, total = summary.groups()
            covers_ok = covers_ok is not False and satisfied == total
        elif harness and line.startswith("VERIFICATION:- "):
            results[harness] = (line.endswith("SUCCESSFUL"), covers_ok)
            harness = None
        elif line == "kani failed":
            problems.append("a Kani run failed before it verified")
    return results, problems


def reject_duplicate_keys(pairs):
    """Reject duplicate JSON object keys instead of keeping only the last value."""
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON key: {key}")
        result[key] = value
    return result


def entry_kind(entry):
    """`proofs`, `trusted` or `unproved` for a well-formed entry, else None."""
    if isinstance(entry, dict) and len(entry) == 1:
        ((kind, value),) = entry.items()
        if (
            kind == "proofs"
            and isinstance(value, list)
            and value
            and all(isinstance(name, str) and name.strip() for name in value)
            and len(set(value)) == len(value)
        ):
            return kind
        if kind in ("trusted", "unproved") and isinstance(value, str) and value.strip():
            return kind
    return None


def record_errors(record, derived):
    """Keys the record lacks or no source derives, and malformed entries."""
    return (
        [f"{key}: no entry" for key in sorted(derived - record.keys())]
        + [
            f"{key}: no source derives this key"
            for key in sorted(record.keys() - derived)
            if not key.startswith(TESTED_PREFIXES)
        ]
        + [
            f"{key}: needs exactly one of a proofs list, a trusted reason or an unproved note"
            for key, entry in sorted(record.items())
            if entry_kind(entry) is None
        ]
    )


def rust_functions(root=ROOT):
    """Every function name the repository's Rust sources define."""
    return {
        name
        for pattern in RUST_SOURCES
        for path in root.glob(pattern)
        for name in re.findall(r"\bfn ([a-z_][a-z0-9_]*)", path.read_text(encoding="utf-8"))
    }


def cited_test_errors(record, functions):
    """Each test a trusted reason cites that no Rust function defines, as a renamed test leaves."""
    return [
        f"{key}: cites {name}, which no Rust function defines"
        for key, entry in sorted(record.items())
        if entry_kind(entry) == "trusted"
        for name in CITED_TEST.findall(entry["trusted"])
        if name not in functions
    ]


def check(record, derived, log):
    """The tally line and every problem with the run and the record."""
    results, errors = harness_results(log)
    errors += [f"{name}: did not verify" for name, (ok, _) in sorted(results.items()) if not ok]
    errors += [f"{name}: left a kani::cover! unsatisfied" for name, (_, covers) in sorted(results.items()) if covers is False]
    errors += [f"{name}: printed no cover summary" for name, (_, covers) in sorted(results.items()) if covers is None]
    errors += record_errors(record, derived)
    tally = collections.Counter(entry_kind(entry) for entry in record.values())
    for key, entry in sorted(record.items()):
        for name in entry.get("proofs", []) if entry_kind(entry) == "proofs" else []:
            matches = [h for h in results if h == name or h.endswith(f"::{name}")]
            if len(matches) != 1:
                errors.append(f"{key}: {name} matches {len(matches)} harnesses in the log")
    if tally["unproved"] and not ALLOWS_UNPROVED:
        errors += [f"{key}: unproved" for key, entry in sorted(record.items()) if entry_kind(entry) == "unproved"]
    # CodeQL's clear-text logging rule takes a `tally["trusted"]` lookup for a secret.
    line = "gates: {proofs} proved, {trusted} trusted, {unproved} unproved".format_map(tally) + f" of {len(record)}"
    return line, errors


def main():
    record = json.loads(RECORD.read_text(), object_pairs_hook=reject_duplicate_keys)
    derived = derived_keys(json.loads(AUTHORITY.read_text()), BACKENDS)
    tally, errors = check(record, derived, Path(sys.argv[1]).read_text())
    errors += cited_test_errors(record, rust_functions())
    print(tally)
    if errors:
        raise SystemExit("boundary gate record:\n  " + "\n  ".join(errors))


if __name__ == "__main__":
    main()
