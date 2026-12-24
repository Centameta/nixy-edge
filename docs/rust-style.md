# Rust style guide

The automatable rules live in [`rustfmt.toml`](../rustfmt.toml) and the
workspace Clippy lints in [`Cargo.toml`](../Cargo.toml). This file covers only
the judgment calls linters cannot catch cleanly; load it for Rust tasks, not as
always-on context. It distills the general-purpose parts of Google's Rust Style
Guide and deliberately drops every Chromium, Fuchsia, and google3-specific rule
(no flat single-directory layout, no `async`/`std::thread` bans, no
`fuchsia_sync::Mutex`, no `chromium::import!()`, no `#[non_exhaustive]` by
default for internal types).

- **Borrow before cloning.** Accept `&T`, `&str`, and `&[T]`, and pass
  borrows through instead of calling `.clone()`; reach for `Rc`/`Arc` only when
  shared ownership is genuinely needed and lifetimes cannot express the access.
- **Name distinct meanings.** Use a newtype such as `NodeId(String)` when the
  same primitive carries two meanings, and an `enum` instead of an opaque
  `bool` parameter like `set_power(true)`.
- **Use `Option` for simple absence.** Return `Option<T>` for "may not be
  there" and `Result<T, E>` when the caller can recover from or must handle the
  failure.
- **Panic only on broken invariants.** `panic!`, `assert!`, and `unreachable!`
  are for states the code guarantees cannot happen; expected failures are
  `Result` values with context.
- **Avoid bare `unwrap`.** Use `if let`/`let ... else` when absence is normal,
  or `expect("why this cannot fail")` when the value is a real invariant.
- **Keep `unsafe` contained.** The workspace forbids `unsafe_code`; if an FFI
  or hardware binding ever needs it, wrap it in a small safe abstraction,
  document the contract under `# Safety`, and add a `SAFETY:` comment at each
  unsafe operation.
- **Do not use `panic::catch_unwind`.** Unwinding is not error handling;
  propagate `Result` instead.
- **Stay on stable.** Do not add unstable features or nightly-only syntax
  unless the task explicitly allows it; the toolchain is pinned in
  `rust-toolchain.toml`.
- **Prefer plain `for` loops.** Use `for` when an iterator chain would mix
  iteration with side effects or exceed a couple of adapters; keep chains for
  pure transformations.
- **Make errors actionable.** Include the offending value, path, or ID in the
  message and keep the underlying cause instead of stringifying it away.
- **Keep functions small and named.** One job per function; a descriptive name
  beats a comment explaining a block.
- **Import explicitly.** Avoid glob imports outside tests so dependencies stay
  visible; `use super::*;` is fine in test modules.
- **Document public items.** Workspace `missing_docs = "warn"` is on: state the
  contract, errors, and panics rather than restating the signature.
