//! Luau interrupt support. Mirrors `mlua::Lua::set_interrupt` / `VmState`.
//!
//! Luau's VM calls a single global `interrupt` callback at safepoints (loop
//! back-edges, calls/returns, GC). mlua exposes this as `Lua::set_interrupt`,
//! taking a Rust closure that returns a [`VmState`] telling the VM whether to
//! continue or to **yield** the current coroutine.
//!
//! luaur's `lua_callbacks().interrupt` is a plain C function pointer, so we
//! install a fixed trampoline ([`interrupt_trampoline`]) and store the
//! reference-counted closure directly in `lua_callbacks().userdata` (on the
//! same `global_State.cb` cache line Luau already loads at safepoints, and
//! portable across thread moves under `send`). The trampoline bumps the strong
//! count so re-entrant `set_interrupt` / `remove_interrupt` calls from inside
//! the hook stay sound, runs it with a borrowed [`Lua`], and:
//!
//! * `Ok(VmState::Continue)`  — returns normally; the VM keeps executing.
//! * `Ok(VmState::Yield)`     — calls `lua_break`, which sets the running
//!   thread's status so the VM unwinds back to `lua_resume` (a *yield* at a
//!   yieldable point; ignored otherwise, exactly like upstream Luau).
//! * `Err(e)`                 — raises `e` as a Lua error via `lua_error`.

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::error::{Error, Result};
use crate::state::Lua;
use crate::sync::XRc;
use crate::sys::*;

/// The action an interrupt callback asks the VM to take. Mirrors
/// `mlua::VmState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmState {
    /// Keep executing.
    Continue,
    /// Yield the currently running coroutine (no-op at a non-yieldable point).
    Yield,
}

#[cfg(feature = "send")]
type InterruptFn = Box<dyn Fn(&Lua) -> Result<VmState> + Send + 'static>;
#[cfg(not(feature = "send"))]
type InterruptFn = Box<dyn Fn(&Lua) -> Result<VmState> + 'static>;

struct InterruptSlot {
    callback: InterruptFn,
}

#[cfg(test)]
static LIVE_INTERRUPTS: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
impl Drop for InterruptSlot {
    fn drop(&mut self) {
        LIVE_INTERRUPTS.fetch_sub(1, Ordering::Relaxed);
    }
}

unsafe fn replace_slot(state: *mut lua_State, next: Option<XRc<InterruptSlot>>) {
    unsafe {
        let cb = lua_callbacks(state);
        let prev = (*cb).userdata as *const InterruptSlot;
        match next {
            Some(slot) => {
                (*cb).userdata = XRc::into_raw(slot) as *mut core::ffi::c_void;
                (*cb).interrupt = Some(interrupt_trampoline);
            }
            None => {
                (*cb).interrupt = None;
                (*cb).userdata = core::ptr::null_mut();
            }
        }
        if !prev.is_null() {
            drop(XRc::from_raw(prev));
        }
    }
}

impl Lua {
    /// Install an interrupt callback. Mirrors `mlua::Lua::set_interrupt`.
    ///
    /// The callback runs at VM safepoints; returning [`VmState::Yield`] yields
    /// the running coroutine, and returning `Err` raises a Lua error.
    pub fn set_interrupt<F>(&self, callback: F)
    where
        F: Fn(&Lua) -> Result<VmState> + crate::sync::MaybeSend + 'static,
    {
        #[cfg(test)]
        LIVE_INTERRUPTS.fetch_add(1, Ordering::Relaxed);
        let slot = XRc::new(InterruptSlot {
            callback: Box::new(callback),
        });
        unsafe { replace_slot(self.state(), Some(slot)) };
    }

    /// Remove a previously installed interrupt callback. Mirrors
    /// `mlua::Lua::remove_interrupt`.
    pub fn remove_interrupt(&self) {
        unsafe { replace_slot(self.state(), None) };
    }
}

/// Drop this VM's interrupt closure. Called from `LuaInner::drop` so the closure
/// (and anything it captured) is released when the owning `Lua` drops.
pub(crate) fn clear_interrupt(state: *mut lua_State) {
    unsafe { replace_slot(state, None) };
}

/// The fixed C trampoline installed as `lua_callbacks().interrupt`.
///
/// `gc` is non-negative only for GC interrupts; mlua ignores GC interrupts in
/// the user callback path, and so do we (return immediately) so the user
/// closure only sees real instruction safepoints.
unsafe extern "C-unwind" fn interrupt_trampoline(state: *mut lua_State, gc: c_int) {
    if unsafe { interrupt_trampoline_inner(state, gc) } {
        unsafe { lua_error(state) };
    }
}

/// Runs the user interrupt callback and pushes any error onto the Lua stack
/// before returning `true`, so all Rust locals drop cleanly before `lua_error`.
unsafe fn interrupt_trampoline_inner(state: *mut lua_State, gc: c_int) -> bool {
    if gc >= 0 {
        // GC step interrupt — not surfaced to the user callback.
        return false;
    }
    let ptr = unsafe { (*lua_callbacks(state)).userdata as *const InterruptSlot };
    if ptr.is_null() {
        return false;
    }
    // Hold our own strong reference across the call so re-entrant
    // `set_interrupt` / `remove_interrupt` cannot free the running closure.
    let slot = unsafe {
        XRc::increment_strong_count(ptr);
        XRc::from_raw(ptr)
    };

    let result = unsafe { Lua::with_borrowed(state, |lua| (slot.callback)(lua)) };
    drop(slot);

    match result {
        Ok(VmState::Continue) => false,
        Ok(VmState::Yield) => {
            unsafe {
                // Request a yield — but only at a yieldable point. Inside a
                // metamethod / C-call boundary Luau's `lua_break` would raise
                // "attempt to break across metamethod/C-call boundary"; upstream
                // (and mlua) silently ignore the yield request there, so we gate it
                // on `lua_isyieldable` and otherwise just continue.
                if lua_isyieldable(state) != 0 {
                    let _ = luaur_vm::functions::lua_break::lua_break(state);
                }
            }
            false
        }
        Err(e) => {
            unsafe { push_error(state, &e) };
            true
        }
    }
}

/// Push `e`'s message as a string error object without invoking `lua_error`.
unsafe fn push_error(state: *mut lua_State, e: &Error) {
    // Use the bare message for a runtime error (so it round-trips back through
    // `pop_error` as `RuntimeError(msg)` without a doubled "runtime error: "
    // prefix); fall back to the full Display for other error kinds.
    let msg = match e {
        Error::RuntimeError(m) => m.clone(),
        other => other.to_string(),
    };
    unsafe {
        // The interrupt fires at an arbitrary VM safepoint where `L->top` may be
        // flush against the call-info top; make room before pushing so the
        // `api_incr_top` stack invariant in `lua_pushlstring` holds.
        lua_rawcheckstack(state, 1);
        lua_pushlstring(state, msg.as_ptr() as *const c_char, msg.len());
    }
}

#[cfg(test)]
pub(crate) fn interrupts_len() -> usize {
    LIVE_INTERRUPTS.load(Ordering::Relaxed)
}
