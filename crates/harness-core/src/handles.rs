//! Keeping this process's standard handles to itself.
//!
//! # The bug this exists to prevent
//!
//! Every surface of this runtime answers on stdout: a hook writes its verdict
//! there, the MCP server speaks its whole protocol there, the status line prints
//! one line there. Whoever launched us reads that stream until it ends.
//!
//! On Windows a stream ends when *every* handle to it is closed - not when we
//! exit. And `CreateProcess` with `bInheritHandles = TRUE`, which is how Rust's
//! `Command` spawns, hands the child **every inheritable handle in our process**,
//! not only the three named in `STARTUPINFO`. The stdout we were given by a
//! shell or by an MCP client arrives inheritable, so it goes to the child, and
//! from the child to anything it leaves running behind it.
//!
//! Measured with zellij, which starts a background server that outlives the
//! command that created it:
//!
//! ```text
//! zellij attach --create-background X -- sh -c true > file   returns at once
//! zellij attach --create-background X -- sh -c true | cat    never returns
//! ```
//!
//! No involvement from this code at all - the difference is one character. Our
//! own `session_run` inherited the same fate, and over MCP it was worse than a
//! hang in a shell: the server's transport is that stdout, so one call wedged
//! the connection for the rest of the session.
//!
//! Redirecting the *child's* stdio to files does not help, because the leak is
//! not through `STARTUPINFO`. Neither does `DETACHED_PROCESS`, which takes away
//! the console and leaves the handle. Both were tried.
//!
//! # Why this is the project's only FFI
//!
//! The flag that governs inheritance is `HANDLE_FLAG_INHERIT`, and the only way
//! to clear it is `SetHandleInformation`. The standard library exposes no
//! equivalent, so there is no non-FFI way to say "this handle is mine". One
//! call, guarded to Windows, is the whole of it.
//!
//! # Why it is safe to do once, globally
//!
//! Nothing here asks a child to *inherit* our stdio: every spawn in this project
//! passes `Stdio::piped()`, a file, or null, and those handles are created
//! inheritable by Rust in their own right. Clearing the flag on our own three
//! therefore takes nothing away - it only stops them travelling somewhere they
//! were never meant to go.

/// Stop this process's standard handles from being inherited by its children.
///
/// Call once, before anything is spawned. Failure is not worth reporting: the
/// handles may be closed, or not be real handles at all (a service with no
/// console), and in either case there is nothing to leak.
#[cfg(windows)]
pub fn seal_std_handles() {
    use std::io::{stderr, stdin, stdout};
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};

    let handles = [
        stdin().as_raw_handle(),
        stdout().as_raw_handle(),
        stderr().as_raw_handle(),
    ];

    for handle in handles {
        if handle.is_null() {
            continue;
        }
        // SAFETY: `handle` comes from the standard streams of this process, so
        // it is a handle this process owns and may change the flags of. The call
        // reads nothing and writes nothing through it; it only clears the
        // inheritance bit. A failure - an already-closed handle, or a stream
        // that is not a real handle - is reported in the return value and
        // deliberately ignored, because a handle we cannot touch is also one we
        // cannot leak.
        unsafe {
            SetHandleInformation(handle as HANDLE, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

/// Nothing to do: POSIX inherits only the descriptors it is told to.
#[cfg(not(windows))]
pub fn seal_std_handles() {}

#[cfg(all(test, windows))]
mod tests {
    use std::io::stdout;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT};

    /// The flag is actually clear afterwards.
    ///
    /// Asked of Windows rather than of our own code: the bug being prevented is
    /// one where the handle travels somewhere we did not look, so the only
    /// answer worth having is the operating system's.
    #[test]
    fn sealing_clears_the_inherit_flag() {
        super::seal_std_handles();

        let handle = stdout().as_raw_handle();
        if handle.is_null() {
            return; // No stdout to seal; nothing to leak either.
        }

        let mut flags: u32 = 0;
        // SAFETY: `handle` is this process's own stdout and `flags` is a live
        // u32 we own. The call only reads the handle's flags.
        let ok = unsafe { GetHandleInformation(handle as HANDLE, &mut flags) };
        assert_ne!(ok, 0, "could not read the handle flags");
        assert_eq!(
            flags & HANDLE_FLAG_INHERIT,
            0,
            "stdout is still inheritable, so a child can still hand it on"
        );
    }
}
