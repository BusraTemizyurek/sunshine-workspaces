# ws-box

The box runtime interface: `BoxRuntime` (`capabilities`, `create`, `hibernate`, `resume`, `destroy`; `capabilities.snapshot` is `"none"`, `"disk"` or `"memory"` and says what survives hibernate; `hibernate` and `resume` each return a `BoxRef`, which may be the same one, and `destroy` accepts either kind of ref and also removes snapshots), `BoxSpec` (namespace, key, image, optional `env`) and `BoxRef`. Core creates a box for each workspace and destroys it on delete through this interface, without knowing which runtime backs it. Also defines `BoxSettings` (a box's config: `type`, `image` and type-specific settings) and ships the `fake` box type: `fake_runtime()`, an in-memory runtime (`snapshot: "disk"`) used by core by default and in tests (it also exposes test-only `boxes`, `snapshots` and `files(ref)` for inspecting state), and its settings parser.

Each box type lives in its own package that exports a runtime factory and a settings parser for its literal `type` (e.g. `ws-box-docker`). The server composes these parsers to validate namespace config.

Optional `list(namespace)` returns a complete inventory of this service's managed
resources in that namespace as `ManagedBox` entries (ref, namespace and key),
including hibernated snapshots. `None` means unsupported: core skips orphan
cleanup. Optional `exists(ref)` checks live boxes **or snapshots**: `Some(false)`
means authoritative absence, `None` means unknown/unsupported, and runtime or
transport failures must return an error, never absence. Both default to
unsupported; the fake implements both, including its separate snapshot map.

## Boundaries

Never add an exec (or any other way to run commands in a box) to `BoxRuntime`: nothing outside the box execs into it; the box pulls. Types, the fake and its settings schema only. No I/O, no runtime-specific code (Docker, cloud sandboxes, …), no dependency on other workspace packages.
