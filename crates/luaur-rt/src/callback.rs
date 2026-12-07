//! The Rust-closure-as-Lua-function trampoline.
//!
//! ## Design (see also the crate-level docs)
//!
//! A user-supplied Rust closure is type-erased to
//! [`BoxedCallback`] = `Box<dyn Fn(&Lua, MultiValue) -> Result<MultiValue>>`.
//! That `Box` is stored inside a Lua userdata created with
//! [`lua_newuserdatadtor`] — the destructor reconstitutes and drops the `Box`,
//! so the closure's captured environment is freed exactly when the GC collects
//! the function. The userdata is then captured as **upvalue 1** of a single
//! C trampoline function ([`trampoline`]) pushed via [`lua_pushcclosurek`]
//! with `nup = 1`.
//!
//! When Lua calls the function:
//!  1. The trampoline fetches upvalue 1 with [`lua_upvalueindex`] and recovers
//!     `&BoxedCallback` from the userdata pointer.
//!  2. It pops all on-stack arguments into a [`MultiValue`].
//!  3. It runs the closure **inside [`catch_unwind`]** — so a `panic!` in user
//!     code can never become a nested panic while we are about to call
//!     [`lua_error`].
//!  4. On success it pushes the results and returns the count.
//!  5. On a returned `Err`, or a caught panic, it pushes a message string and
//!     calls [`lua_error`]. `lua_error` raises the VM's normal longjmp-style
//!     error (a `panic_any(lua_exception)`), which unwinds this trampoline
//!     frame up to the VM's protected-call boundary — the VM's own mechanism.
//!
//! Because the user panic is caught *before* `lua_error` is called, there is
//! never a double-unwind, and a genuine Rust panic in user code surfaces as an
//! ordinary catchable Lua error, not a process abort.

use std::any::TypeId;
#[cfg(not(all(target_arch = "wasm32", panic = "abort")))]
use std::panic::{catch_unwind, AssertUnwindSafe};

use crate::error::{Error, Result};
use crate::function::Function;
use crate::multi::MultiValue;
use crate::state::Lua;
use crate::sys::*;

// ---------------------------------------------------------------------------
// Structured error objects (for errors that must survive the Lua boundary)
// ---------------------------------------------------------------------------
//
// Most callback errors are raised as plain Lua strings via `lua_error`, and
// `Lua::pop_error` rebuilds a flat `Error::RuntimeError`. That keeps the simple,
// message-only error path that the rest of the crate (and its tests) rely on.
//
// A small set of errors, however, carry *structured* meaning that the caller
// must be able to pattern-match after the error has travelled up through a
// `lua_pcall` boundary — specifically `CallbackDestructed` and
// `UserDataDestructed`, raised when a scope-created callback/userdata is invoked
// after its `Lua::scope` has ended. For those we push a **userdata error
// object** holding a boxed `Error` (tagged with a magic `TypeId` header), call
// `lua_error`, and recover the structured error in `pop_error`, wrapping it in
// `Error::CallbackError { cause, .. }` exactly like mlua.

/// The fixed leading layout of a wrapped-error userdata. The `TypeId` lets us
/// recognise our own error object (vs. an arbitrary userdata a script may have
/// raised) before reading the boxed `Error`.
#[repr(C)]
pub(crate) struct WrappedErrorHeader {
    pub(crate) type_id: TypeId,
}

/// The wrapped-error userdata storage: a magic `TypeId` followed by the boxed
/// structured `Error`.
#[repr(C)]
struct WrappedError {
    type_id: TypeId,
    error: Box<Error>,
}

/// A private marker type whose `TypeId` tags our wrapped-error userdata.
struct WrappedErrorTag;

/// The magic tag identifying a luaur-rt wrapped-error userdata.
pub(crate) fn wrapped_error_tag() -> TypeId {
    TypeId::of::<WrappedErrorTag>()
}

/// Destructor for the [`WrappedError`] userdata: drops the boxed `Error`.
unsafe extern "C" fn wrapped_error_dtor(ptr: *mut c_void) {
    if !ptr.is_null() {
        unsafe { core::ptr::drop_in_place(ptr as *mut WrappedError) };
    }
}

/// Whether the given error should be raised as a *structured* userdata error
/// object (so the caller can match on it) rather than a flat string. Only the
/// scope-destruction errors qualify; everything else keeps the string path to
/// preserve backward-compatible `RuntimeError` behavior.
pub(crate) fn is_structured(err: &Error) -> bool {
    match err {
        Error::CallbackDestructed | Error::UserDataDestructed | Error::RecursiveMutCallback => true,
        // A `CallbackError` produced when a *nested* structured error crossed a
        // `pcall` boundary is itself re-raised structured, so each boundary adds
        // one `CallbackError` wrapper layer — mirroring mlua's nested
        // `CallbackError { cause: CallbackError { cause: .. } }`.
        Error::CallbackError { cause, .. } => is_structured(cause),
        _ => false,
    }
}

/// Push a structured [`Error`] as a wrapped-error userdata onto the Lua stack
/// (falling back to a string error if userdata allocation fails), without
/// invoking [`lua_error`].
unsafe fn push_structured_error(state: *mut lua_State, err: Error) {
    unsafe {
        let storage = lua_newuserdatadtor(
            state,
            core::mem::size_of::<WrappedError>(),
            Some(wrapped_error_dtor),
        );
        if storage.is_null() {
            push_lua_error_string(state, &err.to_string());
            return;
        }
        core::ptr::write(
            storage as *mut WrappedError,
            WrappedError {
                type_id: wrapped_error_tag(),
                error: Box::new(err),
            },
        );
    }
}

/// Push a structured [`Error`] as a wrapped-error userdata error object and
/// invoke [`lua_error`]. Diverges (unwinds via the VM's longjmp).
///
/// # Safety
/// `state` must be a valid `lua_State` with at least one free stack slot.
#[allow(dead_code)]
pub(crate) unsafe fn raise_structured_error(state: *mut lua_State, err: Error) -> c_int {
    unsafe {
        push_structured_error(state, err);
        lua_error(state) // diverges (`-> !`)
    }
}

/// If the value at stack index `idx` is a luaur-rt wrapped-error userdata,
/// return a clone of the contained [`Error`]. Does not pop.
///
/// # Safety
/// `state` must be valid and `idx` a valid (absolute) stack index.
pub(crate) unsafe fn recover_wrapped_error(state: *mut lua_State, idx: c_int) -> Option<Error> {
    unsafe {
        if lua_type(state, idx) != ttype::USERDATA {
            return None;
        }
        let ptr = lua_touserdata(state, idx);
        if ptr.is_null() {
            return None;
        }
        // Read the header's TypeId; only our wrapped errors carry the magic tag.
        let header = &*(ptr as *const WrappedErrorHeader);
        if header.type_id != wrapped_error_tag() {
            return None;
        }
        let wrapped = &*(ptr as *const WrappedError);
        Some((*wrapped.error).clone())
    }
}

/// The type-erased boxed callback stored in the trampoline's upvalue userdata.
///
/// Under the `send` feature the boxed closure is additionally `Send` (so a
/// callback may capture `Send` data moved in from another thread and the whole
/// VM can be moved across threads). Without the feature the `+ Send` bound is
/// absent and this is byte-identical to before. See [`crate::sync::MaybeSend`].
#[cfg(feature = "send")]
pub(crate) type BoxedCallback = Box<dyn Fn(&Lua, MultiValue) -> Result<MultiValue> + Send>;

/// See the `send`-gated variant above.
#[cfg(not(feature = "send"))]
pub(crate) type BoxedCallback = Box<dyn Fn(&Lua, MultiValue) -> Result<MultiValue>>;

/// The destructor installed on the callback userdata: reconstruct the `Box`
/// inside the userdata storage and drop it (calling `Drop` on captures).
///
/// `lua_newuserdatadtor` stores the data inline; `lua_touserdata` returns a
/// pointer to that storage, which is exactly where we wrote the
/// `BoxedCallback`. We drop it in place.
unsafe extern "C" fn callback_dtor(ptr: *mut c_void) {
    if !ptr.is_null() {
        let bc = ptr as *mut BoxedCallback;
        unsafe { core::ptr::drop_in_place(bc) };
    }
}

#[cfg(feature = "send")]
pub(crate) type StackCallback = Box<dyn Fn(&Lua, c_int) -> Result<c_int> + Send>;

#[cfg(not(feature = "send"))]
pub(crate) type StackCallback = Box<dyn Fn(&Lua, c_int) -> Result<c_int>>;

unsafe extern "C" fn stack_callback_dtor(ptr: *mut c_void) {
    if !ptr.is_null() {
        let bc = ptr as *mut StackCallback;
        unsafe { core::ptr::drop_in_place(bc) };
    }
}

unsafe fn stack_trampoline(state: *mut lua_State) -> c_int {
    match unsafe { stack_trampoline_inner(state) } {
        Ok(n) => n,
        Err(()) => unsafe { lua_error(state) },
    }
}

unsafe fn stack_trampoline_inner(state: *mut lua_State) -> core::result::Result<c_int, ()> {
    unsafe {
        let ud = lua_touserdata(state, lua_upvalueindex(1));
        if ud.is_null() {
            push_lua_error_string(state, "luaur-rt: missing callback upvalue");
            return Err(());
        }
        let callback = &*(ud as *const StackCallback);
        let nargs = lua_gettop(state);
        Lua::with_borrowed(state, |lua| {
            #[cfg(not(all(target_arch = "wasm32", panic = "abort")))]
            let outcome: std::thread::Result<Result<c_int>> =
                catch_unwind(AssertUnwindSafe(|| callback(lua, nargs)));
            #[cfg(all(target_arch = "wasm32", panic = "abort"))]
            let outcome: core::result::Result<Result<c_int>, ()> = Ok(callback(lua, nargs));

            match outcome {
                Ok(Ok(n)) => Ok(n),
                Ok(Err(err)) => {
                    lua_settop(state, nargs);
                    let _ = lua_checkstack(state, 1);
                    if is_structured(&err) {
                        push_structured_error(state, err);
                    } else {
                        push_lua_error_string(state, &err.to_string());
                    }
                    Err(())
                }
                #[cfg(not(all(target_arch = "wasm32", panic = "abort")))]
                Err(panic_payload) => {
                    lua_settop(state, nargs);
                    let _ = lua_checkstack(state, 1);
                    let msg = panic_message(&panic_payload);
                    push_lua_error_string(state, &format!("rust panic: {msg}"));
                    Err(())
                }
                #[cfg(all(target_arch = "wasm32", panic = "abort"))]
                Err(()) => Err(()),
            }
        })
    }
}

pub(crate) fn create_stack_callback_function(
    lua: &Lua,
    callback: StackCallback,
) -> Result<Function> {
    let state = lua.state();
    unsafe {
        let storage = lua_newuserdatadtor(
            state,
            core::mem::size_of::<StackCallback>(),
            Some(stack_callback_dtor),
        );
        if storage.is_null() {
            return Err(Error::runtime(
                "luaur-rt: failed to allocate callback userdata",
            ));
        }
        core::ptr::write(storage as *mut StackCallback, callback);
        lua_pushcclosurek(
            state,
            Some(stack_trampoline),
            c"luaur-rt-callback".as_ptr(),
            1,
            None,
        );
        Ok(Function::from_ref(lua.pop_ref()))
    }
}

/// The one C trampoline shared by every `create_function` closure.
///
/// Error paths push the Lua error value inside `trampoline_inner` and return
/// `Err(())` so every Rust heap local (`args`, `results`, `err`, `msg`, `lua`)
/// drops normally before `lua_error` unwinds or jumps across a JS trampoline.
unsafe fn trampoline(state: *mut lua_State) -> c_int {
    match unsafe { trampoline_inner(state) } {
        Ok(n) => n,
        Err(()) => unsafe { lua_error(state) },
    }
}

unsafe fn trampoline_inner(state: *mut lua_State) -> core::result::Result<c_int, ()> {
    unsafe {
        // 1. Recover the boxed callback from upvalue 1.
        let ud = lua_touserdata(state, lua_upvalueindex(1));
        if ud.is_null() {
            push_lua_error_string(state, "luaur-rt: missing callback upvalue");
            return Err(());
        }
        let callback = &*(ud as *const BoxedCallback);

        // 2. Borrow a non-owning Lua handle for the calling thread (cached for main).
        Lua::with_borrowed(state, |lua| {
            // 3. Pull the arguments off the stack into a MultiValue. They occupy
            //    stack indices 1..=nargs.
            let nargs = lua_gettop(state);
            let args = match collect_args(lua, nargs) {
                Ok(a) => a,
                Err(e) => {
                    push_lua_error_string(state, &e.to_string());
                    return Err(());
                }
            };

            // 4. Run the user closure inside catch_unwind when unwinding is enabled
            //    so a user `panic!` never becomes a nested panic when we then call
            //    lua_error. Under wasm32 + panic=abort, catch_unwind is a no-op.
            #[cfg(not(all(target_arch = "wasm32", panic = "abort")))]
            let outcome: std::thread::Result<Result<MultiValue>> =
                catch_unwind(AssertUnwindSafe(|| callback(lua, args)));
            #[cfg(all(target_arch = "wasm32", panic = "abort"))]
            let outcome: core::result::Result<Result<MultiValue>, ()> = Ok(callback(lua, args));

            match outcome {
                Ok(Ok(results)) => {
                    let n = results.len() as c_int;
                    if lua_checkstack(state, n.max(1)) == 0 {
                        push_lua_error_string(state, "too many results to return to Lua");
                        return Err(());
                    }
                    for v in results.iter() {
                        if let Err(e) = lua.push_value(v) {
                            push_lua_error_string(state, &e.to_string());
                            return Err(());
                        }
                    }
                    Ok(n)
                }
                Ok(Err(err)) => {
                    if is_structured(&err) {
                        push_structured_error(state, err);
                    } else {
                        push_lua_error_string(state, &err.to_string());
                    }
                    Err(())
                }
                #[cfg(not(all(target_arch = "wasm32", panic = "abort")))]
                Err(panic_payload) => {
                    let msg = panic_message(&panic_payload);
                    push_lua_error_string(state, &format!("rust panic: {msg}"));
                    Err(())
                }
                #[cfg(all(target_arch = "wasm32", panic = "abort"))]
                Err(()) => Err(()),
            }
        })
    }
}

/// The actual `lua_CFunction` pointer (an `Option<unsafe fn(...)>`).
fn trampoline_ptr() -> lua_CFunction {
    Some(trampoline)
}

/// Collect stack arguments `1..=nargs` into a [`MultiValue`].
unsafe fn collect_args(lua: &Lua, nargs: c_int) -> Result<MultiValue> {
    let mut m = MultiValue::with_capacity(nargs.max(0) as usize);
    for i in 1..=nargs {
        m.push_back(lua.value_from_stack(i)?);
    }
    Ok(m)
}

/// Push `msg` as the Lua error string without invoking [`lua_error`].
unsafe fn push_lua_error_string(state: *mut lua_State, msg: &str) {
    unsafe {
        lua_pushlstring(state, msg.as_ptr() as *const c_char, msg.len());
    }
}

/// Best-effort extraction of a panic payload's message.
#[cfg(not(all(target_arch = "wasm32", panic = "abort")))]
fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Build a [`Function`] from a type-erased boxed callback. Used by
/// [`Lua::create_function`] and the userdata method machinery.
pub(crate) fn create_callback_function(lua: &Lua, callback: BoxedCallback) -> Result<Function> {
    let state = lua.state();
    unsafe {
        // Allocate userdata sized for a BoxedCallback, with our dtor.
        let storage = lua_newuserdatadtor(
            state,
            core::mem::size_of::<BoxedCallback>(),
            Some(callback_dtor),
        );
        if storage.is_null() {
            return Err(Error::runtime(
                "luaur-rt: failed to allocate callback userdata",
            ));
        }
        // Move the box into the userdata storage (do NOT run its drop here).
        core::ptr::write(storage as *mut BoxedCallback, callback);

        // The userdata is now on top of the stack; capture it as upvalue 1 of
        // the trampoline closure.
        lua_pushcclosurek(
            state,
            trampoline_ptr(),
            c"luaur-rt-callback".as_ptr(),
            1, // nup: consumes the userdata above as upvalue 1
            None,
        );
        // The closure is now on top; take a registry ref.
        Ok(Function::from_ref(lua.pop_ref()))
    }
}

/// Neutralise a scope-created callback: replace the boxed closure stored in the
/// function's upvalue-1 userdata with a sentinel that always returns
/// [`Error::CallbackDestructed`], dropping the original closure (and thereby
/// ending any borrows it held).
///
/// This is the **invalidation half** of `Lua::scope`'s soundness guarantee: the
/// original closure (which may borrow non-`'static` data) is dropped here, on
/// scope exit, *before* the borrowed data's lifetime can end. The Lua function
/// object itself is left fully valid — only its behavior changes to "destructed"
/// — so a post-scope call from Lua hits the sentinel and surfaces as
/// `CallbackError { cause: CallbackDestructed }` instead of touching freed
/// memory.
///
/// Must be called while the scope (and hence the VM) is still alive.
pub(crate) fn destruct_callback(func: &Function) {
    let lua = func.lua();
    let state = lua.state();
    unsafe {
        // Push the function, then fetch its upvalue 1 (the callback userdata).
        func.push_to_stack();
        let name = lua_getupvalue(state, -1, 1);
        if name.is_null() {
            // No upvalue (should not happen for our callbacks); just pop the fn.
            lua_pop(state, 1);
            return;
        }
        // stack: [func, upvalue-userdata]
        let ud = lua_touserdata(state, -1);
        if !ud.is_null() {
            let slot = ud as *mut BoxedCallback;
            // Swap in the sentinel; the returned old box is dropped at end of
            // scope here, running Drop on the original closure's captures.
            let sentinel: BoxedCallback = Box::new(|_lua, _args| Err(Error::CallbackDestructed));
            let old = core::ptr::replace(slot, sentinel);
            drop(old);
        }
        // Pop the upvalue and the function.
        lua_pop(state, 2);
    }
}
