# AGENTS.md

## Verifying Changes

*   **CI Standard:** `make verify` (formatting, Clippy, docs, tests, and the
    script checks). Run it before handing off.
*   **Rust-only Fast Path:**
    ```sh
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings # Pedantic, denies warnings
    cargo test --workspace # Use `cargo test -p terra --lib` for terra units
    ```
*   **Scripts read Rust sources:** checks under `scripts/` parse source text
    (fixture paths in `test_fixtures.rs`). The fast path skips them; after
    moving or renaming code, run `make verify-source`.
*   **Agent skill:** `skills/terra-box/SKILL.md` is rendered from
    `packaging/agent-skill.md` and `docs/{recipe,manifest}.md`. After editing
    any of them, run `make skill` and commit the result; `make verify-source`
    fails on drift.
*   **Kernel ABI header:** `kernel/overlay/include/linux/terra_abi.h` is
    rendered from `terra-protocol`. After changing a constant it carries, run
    `make kernel-abi` and commit the result; the protocol tests fail on drift.
*   **CLI Updates:** `crates/terra/src/cli.rs` is the source of truth for the man
    pages; `make man` re-renders them (they are generated, not committed).
*   **Boot Tests:** Requires `/dev/kvm`. Run: `make dist && TERRA_BIN=$PWD/dist/terra cargo test -p terra --test boot -- --ignored`
*   **Feature acceptance:** `sh acceptance/run.sh --terra dist/terra` (Windows:
    `acceptance/run.ps1`). Keep both runners' steps identical; a new
    user-facing feature gets a step in both.
*   **Seccomp policy:** the Linux allowlists in
    `crates/terra-sandbox/src/linux/policy/` are generated from code, not
    written by hand. After a change that can alter which syscalls a sandboxed
    role reaches (new code paths, dependency or toolchain bumps), run
    `make policy` on each Linux architecture and commit the reviewed diff;
    CI's `make policy-check` fails on any drift. When the generator refuses a
    site, make the code analyzable rather than widening the policy by hand. New
    host operations still need boot-test coverage, which runs under the
    allowlist.

## Threat model

Terra's filesystem defenses protect the VM boundary: a guest must not use its
guest filesystem or configured mounts to escape into the host or gain host
privileges. The host and its box filesystems are trusted; guest-written share
contents are not treated as a host security boundary, and concurrent host
local mutation is out of scope. Host-side code should therefore stay KISS and
should not add elaborate defenses without a new threat-model requirement.

## Proofs

*   **Every way out of the VM is a gate:** host code that takes
    guest-controlled data. Gates come from derived lists only: the device
    imports (`scripts/checks/component-authority.json`), each backend's exit
    decoding and the `VcpuExit` variants, the messages a host process decodes,
    and what the host reads from where the guest or the VM worker can write.
    `scripts/checks/boundary-gates.json` records each gate as proved, trusted
    (with its reason) or unproved (with what is missing); `make kani` checks it
    against the run and prints the tally, and a new import, backend, exit,
    message, writable grant or CLI verb fails until it has an entry.
*   **One contract:** for every value the guest controls, the host effect stays
    inside this VM's grants and the gate does not panic. Denial of service is out
    of scope; syscalls, kernel semantics and third-party runtimes stay trusted.
*   **The glue rule:** a gate is thin glue (an `impl …::Host` body looks up a
    resource and calls the check) around one small pure check, which a harness
    drives with `kani::any()`. A proof drives the check the glue calls, never a
    copy of the rule. Where glue reaches the host only through a boundary
    type's public API (`ShareHandle`), the proofs drive that type, and the code
    between them stays unproved for panics.
*   **The platform pattern:** OS calls stay in the platform file and every
    decision moves into a module built on every OS, so Kani on Linux proves it
    (`share/windows_rules.rs`, `memory/allocations.rs`).
*   **Keep it provable:** proofs live in their own `proofs.rs`
    (`#[cfg(kani)] mod proofs;`).
    *   Always set `#[kani::unwind(N)]`; prefer concrete lengths (const
        generics) over symbolic-length buffers.
    *   Stub syscalls and validators with recording models, and compose with
        the validators' own proofs.
    *   Keep checks out of code Kani cannot harness: Wasmtime's
        `ResourceTable`, tokio, std `HashMap`, `Arc` drop glue.
    *   Keep each harness under 5 minutes, with `TMPDIR` on disk and a memory
        cap; "CBMC failed" with no failed property means out of memory.
*   **Mutation-test each property** (break the check the gate's glue calls,
    watch the proof fail) and give it a `kani::cover!` on its success path;
    `make kani` fails on an unreached or missing cover.
*   **Delete a test a proof fully covers;** keep tests for real-OS behaviour,
    inputs past the proof's bound, and code Kani cannot build (Windows).

## Safety

*   **Put a limit on what a guest or peer can grow:** each queue, buffer and table
    has a fixed bound in a named constant. A component also has a memory limit,
    and an allocation past it traps. At a bound, refuse, reset or log; never lose
    stream or file data silently.
*   **Every wait can end:** a wait on the guest or a peer ends with a deadline, a
    closed channel or shutdown. A retry that can fail again at once pauses first.
*   **No recursion over a guest-controlled depth,** and that includes `Drop`: walk
    it in a loop (`remove_if_unused` in the share component's `nodes.rs`), because
    a stack overflow cannot be handled.
*   **Overflow panics in releases too** (`overflow-checks = true`), so arithmetic
    on untrusted values uses `checked_*`, or `saturating_*` where the clamped
    value is correct; `wrapping_*` is for counters that wrap by design (virtio
    ring indexes, vsock credit).
*   **Check related constants at compile time:** when one constant must fit
    another, put `const _: () = assert!(...)` beside it. Do the same for the size
    of a `#[repr(C)]` struct with padding or reserved fields.
*   **Handle every error, or discard it on purpose:** `let _ =` is for failures
    that leave nothing to do (best-effort cleanup, a peer that already left).
    Otherwise return or log it.
*   **Copy a header, descriptor or control message out of guest RAM once,** then
    validate and use that copy: vCPUs keep running and can rewrite the original
    between two reads.
*   **Set the library options a design relies on explicitly,** even when they match
    the default (`apply_device_settings` for Wasmtime, `yamux_config`), so an
    upgrade cannot change them.
*   **Test what must be rejected:** unless a proof covers it, a check is tested
    with the last accepted value, the first rejected one and malformed input, and
    an error path with a test that makes the failure happen.

## Portability

`crates/terra-agent/` and `crates/terra-protocol/` must be built with portability in mind for Linux, macOS, and Windows. Isolate platform-specific APIs behind explicit conditional compilation and keep shared code platform-neutral.

Minimize `#[cfg(...)]` branching: share platform-neutral logic unconditionally, and when platform-specific code or tests are unavoidable, group them into one module or thin shim instead of scattering per-function or inline `#[cfg]` attributes.

Other crates also carry `cfg(windows)` and `cfg(target_os = "macos")` paths, so
a Linux build does not compile them. Clippy the workspace for
`x86_64-pc-windows-gnu` and `aarch64-apple-darwin` when touching shared APIs;
Wasmtime's build script needs a C compiler, so point `CC_<triple>` at a wrapper
that drops `--target=*`, `-arch`, `arm64`, `-mmacosx-version-min=*`, and `-Wl,-O?`
and runs `zig cc -target x86_64-windows-gnu` / `aarch64-macos`, with
`AR_<triple>` set to `zig ar`.

## Comments

**Default: no comment.** Code and names carry the *what*; a comment exists only
for a *why* the code cannot state. Before keeping one, grep for its rationale in
the tests and in the definition that owns the concept; if a rename can absorb it
or it is already pinned elsewhere, the comment goes.

*   **Delete** if the comment restates the code or the name at first sight (a
    doc that lists the function body's lines, a variant doc that repeats the
    match arm's guard).
*   **Delete** if a test's doc comment already states the rationale, even
    near-verbatim, and that test fails when the code is "simplified". The
    test's copy is the pinned one; with no such test, the code keeps its why.
*   **Point, don't repeat,** when the code looks deliberately wrong (an odd
    ordering, a mismatched fixture): one line, `see <test_name>`. Keep these
    rare — nothing checks that the test name still exists.
*   **Delete** if the rationale lives at the thing's definition (a helper's doc,
    an enum variant's doc, a module doc). Use sites stay silent or point:
    `see [Foo]`.
*   **Delete** if the doc names another command instead of saying what the code
    does ("Answer whether terra setup would…" is wrong; describe the act).
*   **Keep** security rationales (name the attack and the trigger), deliberate
    inaction (why the obvious change is wrong), non-obvious ordering (lock
    before delete), platform quirks, and what a signature cannot say: what
    `Ok(())` or `Ok(None)` means, a bool param that cannot become an enum
    (fixed by WIT or a trait), or a tuple/`(File, bool)` return's flag.
*   **Keep** `SAFETY:` on `unsafe` and `ponytail:` debt markers.
*   **Rename over annotate:** if the comment exists to decode a vague name,
    rename instead. Precedent: adopt → new_pin, Suspect → GuestWritableFile,
    file → recipe_or_manifest, Pinning → PinAction, repinned_by_manifest →
    manifest_divergence, KILL_GRACE → KILL_REAP_WAIT, (File, bool) →
    PreparedBox { lock, fresh_rootfs }, readonly: bool → AccessMode. Names
    must match reality: no past tense for would-be states, no `check_`/`has_`
    prefix on a function that returns the thing.
*   **Invariants are enforced, never narrated:** a comment claiming a property
    ("every field is accounted for", "these stay the same length") needs the
    test or compile-time shape (exhaustive destructure, type, const) that fails
    when it breaks — otherwise reword it as intent or delete it.

**Style, when keeping:**

*   **Budget:** at most two sentences; one clause is usually enough.
*   **Short sentences; name the referent** — no "it" that could be anything.
*   **Hypotheticals:** "would" for what happens *without* the code; present
    tense for what the code does.
*   **Module docs:** one or two lines naming the module's job, no route-maps.
*   **Enum/struct docs:** one line naming what the type is; variant docs go
    unless a name alone cannot carry the meaning.
*   **User-facing error/help text is a legitimate home for the why;** a
    comment repeating it gets deleted (clap help text is the pinned copy).
*   **Examples go in the doc only if the user asks for one**, mirroring the
    scenario the test already plays.
*   **Tests are exempt** from the budget: a test's doc comment states the
    property it pins, at whatever length that takes.

## Naming

**Self-documenting names are the first line of explanation.**

*   **Be Descriptive:** Prefer `uncommitted_dirty_files` over `files`.
*   **Types & Policies:** Name what they are (`SessionOutcome`), not when they happen; types are nouns.
*   **Functions:** Name ordinary functions as verb phrases describing an action
    (`resolve_pinned_box`, `send_file_into_box`). Rust trait methods,
    constructors, and established conversion APIs (`from_*`, `into_*`, `as_*`,
    `to_*`) may follow their idiomatic names.
*   **Variables:** Name values as nouns describing what they hold
    (`uncommitted_dirty_files`); name booleans as truthful predicates using
    `is_`, `has_`, or `can_` when those prefixes fit.
*   **Constants:** Use descriptive `SCREAMING_SNAKE_CASE` names
    (`MAX_GUEST_CLAIMED_BYTES`), and import them under their own name rather
    than re-exporting an alias.
*   **Enums over bare bools:** a parameter whose call sites read `f(x, true)`
    becomes an enum (`AccessMode::ReadOnly`, `Denial::NameLookup`).
*   **Sibling names pair up:** names that answer each other read together
    (`takes_the_box` / `takes_only_the_box`).
*   **The name is the contract at the use site:** if a call site needs the
    comment to decode it, the name is wrong (`EGRESS_FLOOR` over `FLOOR_MODE`,
    `MAX_GUEST_CLAIMED_BYTES` over `MAX_CP_BYTES`).
*   **Related names stay consistent:** use one term for one concept and keep
    shared stems and parts of speech aligned across an API.
*   **Units go last:** a raw number's name ends in its unit (`_BYTES`, `_SECS`,
    `_NANOS`), above all the `u64` nanoseconds that components pass to WASI
    clocks. A `Duration` needs no unit. Limits keep the `MAX_` prefix.
*   **Swappable parameters:** neighboring parameters of the same type keep one
    order across the API (`guest_port, host_port`), because neither the compiler
    nor clippy sees a swap; values that travel together become a struct
    (`ConnectionId`).
*   **Avoid Shadowing:** Do not name a local variable the same as a module it calls (e.g., don't use `state` if calling `state::get()`).
*   **Extract Closures:** Turn complex inline closures into named functions.
*   **CLI Flags:** Name them for what they actually do (`--trust-recipe`), not past usage (`--force`). Update the README when renaming.

## Structure

*   **Exhaustive matches, no wildcard:** a new variant is a compile error until
    classified, so the decision is made where the type lives — not in a
    hardcoded list that renames can break.
*   **One definition for anything rendered twice** (help texts, config
    output), pinned against clap/serde by tests in both directions.
*   **One owner per protocol fact:** interface names, register offsets, limits,
    and artifact names are one constant in the module that owns the protocol;
    everything else imports it, and messages format the constant instead of
    restating its value. Tests that pin an external contract keep the literal.
*   **Component streams go through `component::relay`:** host code hands the
    guest an async stream, channel, or `TryWrite` buffer and stays plain async;
    `StreamProducer`/`StreamConsumer` impls live only in `relay`. A writer into
    host memory uses `DirectSink`.
*   **Bulk bytes never enter a device component:** a component names guest
    ranges, and the host moves the bytes between guest RAM and the file, socket
    or pipe through `GuestRam::resolve_runs`. Only headers, descriptors and
    control messages are read into Wasm.
*   **Derive facts from types and tests; hardcode only decisions.** A UI
    decision ("does `terra <verb> dev` get a hint") is written down, not
    computed at runtime.
*   **Split long functions along their branches:** the parent keeps the branches
    and the state; helpers do straight-line work and return what should change.
    `#[allow(clippy::too_many_lines)]` is for tests and for one exhaustive match
    that reads best whole (`dispatch_kernel_exit`).
*   **Fix, don't defer:** a defect in the code being changed is fixed now or
    reported, never left as a `TODO`. `ponytail:` marks a chosen limit and says
    when to lift it.
*   **A new dependency is code to trust and audit,** and on Linux it can change the
    seccomp policy: use std or a crate already in the tree first.
*   **Test-only code lives in test modules:** new or moved test-only code (a
    helper, constructor, or accessor only tests use) goes in the owning
    module's `#[cfg(test)] mod tests` (`pub(crate)` when other modules' tests
    need it), never as a `#[cfg(test)]` item beside production code. Existing
    helpers outside a test module move when they are next touched.

## Performance

*   **Sketch before building:** for a change to a data path or to what each box
    costs, first estimate memory per box, guest exits and interrupts, copies, and
    idle wakeups.
*   **Then measure against the base commit,** and report the cost next to the gain.
    Many boxes share a host, so a modest speedup does not justify more memory per
    box.
*   **Batch what is ready; do not wait for more:** the host already merges a
    device's raises into one interrupt (`DeviceInterrupt`), and holding back a
    completion stalls a guest that idles until it arrives.

## User-facing text

*   **Short; lead with what it is**, not what it isn't.
*   **Examples go in `after_long_help`** — `-h` stays a summary.
*   **Errors name the mistake and the fix**, or offer the working spelling.
*   **Machine-readable outputs prefer `snake_case`** (JSON
    keys, serialized enum variants like `setting_up`, `not_created`).
