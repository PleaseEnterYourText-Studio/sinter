//! `sinter-web` — standard web platform primitives for the Sinter runtime.
//!
//! This crate is the clean web-track extension from the Week-4 anchoring
//! decisions: only standard web APIs, built directly on [`sinter-core`]
//! ([`Extension`] trait), never touching the `!Send` owner-thread contract or
//! resource drop ordering. Node/Bun compatibility experiments belong to the
//! separate `sinter-node-lite` crate, not here.
//!
//! # Implemented today (Week 4 Step 1)
//!
//! [`WebExtension`] installs a JS-visible [`AbortController`]/`AbortSignal`
//! wired to the core [`sinter_core::AbortHandle`] primitive:
//!
//! * `AbortController` owns an `AbortHandle` resource in `OpState` (a
//!   monotonic rid); `controller.abort(reason)` flips the native flag and
//!   dispatches `'abort'` listeners **synchronously** (web-spec semantics);
//! * `signal.aborted` queries the native side, so aborts from workers or any
//!   other handle clone are visible in JS;
//! * `AbortSignal.any(sources)` builds a child signal that follows its
//!   parents through listener-based cascade (first parent wins, second
//!   abort is a no-op);
//! * `web.deferWithSignal(signal)` is the fetch-style async-bridge sample:
//!   it binds the signal's handle to a new pending promise, so aborting the
//!   controller rejects that promise with an `AbortError` at the next
//!   `poll_event_loop` (first settlement wins).
//!
//! # Known boundaries (documented, not bugs)
//!
//! * A *native-side* abort (a worker or other `AbortHandle` clone aborting
//!   without going through JS) is visible through `signal.aborted`, but it
//!   does not dispatch the `'abort'` listeners — the native flag carries no
//!   reason and no JS runs on the native path. Fetch-style ops do not need
//!   the event: their pending promises are rejected by `poll_event_loop`
//!   with the core `AbortError`. Closing the JS event gap is future work.
//! * `reason` lives on the JS side only; a native abort therefore surfaces
//!   as the default `AbortError` when re-thrown via `throwIfAborted()`.

#![warn(missing_docs)]

mod abort;
mod url;

pub use abort::{LAST_DEFERRED_PROMISE_ID, WebExtension};
