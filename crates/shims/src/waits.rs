//! `LEONIDA_TRACE_WAITS=1`: the title's waits on events and semaphores, and its `SetEvent` and `ReleaseSemaphore`
//! calls, go through here so `xbox_d3d12::wait_trace` can note the long ones and what they waited on. Off, none of
//! these shims exist and the calls go straight to Windows.

use crate::Shim;

pub fn shims() -> Vec<Shim> {
    #[cfg(windows)]
    {
        if !xbox_d3d12::wait_trace::enabled() {
            return Vec::new();
        }
        imp::list()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Counts one `Sleep` of the title (called from the sleep shim, which waits on a timer for short sleeps).
#[cfg(windows)]
pub(crate) fn slept(milliseconds: u32, start: std::time::Duration) {
    imp::finish("Sleep", &[], milliseconds, start, 0);
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::time::Duration;

    use windows_sys::Win32::System::Threading::{
        GetCurrentThreadId, ReleaseSemaphore, SetEvent, WaitForMultipleObjects,
        WaitForMultipleObjectsEx, WaitForSingleObject, WaitForSingleObjectEx,
    };
    use xbox_d3d12::wait_trace::{self, Wait};

    use crate::Shim;
    use crate::trace::calling_site;

    type Handle = *mut c_void;

    const DLLS: &[&str] = &[
        "kernel32.dll",
        "kernelbase.dll",
        "api-ms-win-core-synch-l1-1-0.dll",
        "api-ms-win-core-synch-l1-2-0.dll",
        "api-ms-win-core-synch-l1-2-1.dll",
    ];

    pub fn list() -> Vec<Shim> {
        let calls: [(&'static str, usize); 6] = [
            ("WaitForSingleObject", wait_single as *const () as usize),
            (
                "WaitForSingleObjectEx",
                wait_single_ex as *const () as usize,
            ),
            (
                "WaitForMultipleObjects",
                wait_multiple as *const () as usize,
            ),
            (
                "WaitForMultipleObjectsEx",
                wait_multiple_ex as *const () as usize,
            ),
            ("SetEvent", set_event as *const () as usize),
            ("ReleaseSemaphore", release_semaphore as *const () as usize),
        ];
        calls
            .into_iter()
            .flat_map(|(name, address)| DLLS.iter().map(move |dll| Shim { dll, name, address }))
            .collect()
    }

    fn thread_name() -> String {
        match std::thread::current().name() {
            Some(name) => name.to_string(),
            // SAFETY: a plain query of the calling thread.
            None => format!("thread {}", unsafe { GetCurrentThreadId() }),
        }
    }

    pub fn finish(
        kind: &'static str,
        handles: &[usize],
        timeout_ms: u32,
        start: Duration,
        result: u32,
    ) {
        let thread = thread_name();
        wait_trace::finished(&Wait {
            kind,
            handles,
            timeout_ms,
            start,
            end: wait_trace::now(),
            result,
            site: calling_site(),
            thread: &thread,
        });
    }

    unsafe extern "win64" fn wait_single(handle: Handle, milliseconds: u32) -> u32 {
        if milliseconds == 0 {
            // SAFETY: the program's arguments, passed on unchanged.
            return unsafe { WaitForSingleObject(handle, 0) };
        }
        let start = wait_trace::now();
        // SAFETY: the program's arguments, passed on unchanged.
        let result = unsafe { WaitForSingleObject(handle, milliseconds) };
        finish(
            "WaitForSingleObject",
            &[handle as usize],
            milliseconds,
            start,
            result,
        );
        result
    }

    unsafe extern "win64" fn wait_single_ex(
        handle: Handle,
        milliseconds: u32,
        alertable: i32,
    ) -> u32 {
        if milliseconds == 0 {
            // SAFETY: the program's arguments, passed on unchanged.
            return unsafe { WaitForSingleObjectEx(handle, 0, alertable) };
        }
        let start = wait_trace::now();
        // SAFETY: the program's arguments, passed on unchanged.
        let result = unsafe { WaitForSingleObjectEx(handle, milliseconds, alertable) };
        finish(
            "WaitForSingleObjectEx",
            &[handle as usize],
            milliseconds,
            start,
            result,
        );
        result
    }

    fn handles_of(count: u32, handles: *const Handle) -> Vec<usize> {
        if handles.is_null() {
            return Vec::new();
        }
        // SAFETY: the program passes `count` handles, as Windows requires.
        unsafe { std::slice::from_raw_parts(handles, count.min(64) as usize) }
            .iter()
            .map(|h| *h as usize)
            .collect()
    }

    unsafe extern "win64" fn wait_multiple(
        count: u32,
        handles: *const Handle,
        wait_all: i32,
        milliseconds: u32,
    ) -> u32 {
        if milliseconds == 0 {
            // SAFETY: the program's arguments, passed on unchanged.
            return unsafe { WaitForMultipleObjects(count, handles, wait_all, 0) };
        }
        let list = handles_of(count, handles);
        let start = wait_trace::now();
        // SAFETY: the program's arguments, passed on unchanged.
        let result = unsafe { WaitForMultipleObjects(count, handles, wait_all, milliseconds) };
        finish("WaitForMultipleObjects", &list, milliseconds, start, result);
        result
    }

    unsafe extern "win64" fn wait_multiple_ex(
        count: u32,
        handles: *const Handle,
        wait_all: i32,
        milliseconds: u32,
        alertable: i32,
    ) -> u32 {
        if milliseconds == 0 {
            // SAFETY: the program's arguments, passed on unchanged.
            return unsafe { WaitForMultipleObjectsEx(count, handles, wait_all, 0, alertable) };
        }
        let list = handles_of(count, handles);
        let start = wait_trace::now();
        // SAFETY: the program's arguments, passed on unchanged.
        let result =
            unsafe { WaitForMultipleObjectsEx(count, handles, wait_all, milliseconds, alertable) };
        finish(
            "WaitForMultipleObjectsEx",
            &list,
            milliseconds,
            start,
            result,
        );
        result
    }

    unsafe extern "win64" fn set_event(handle: Handle) -> i32 {
        wait_trace::event_signalled(handle as usize, calling_site());
        // SAFETY: the program's argument, passed on unchanged.
        unsafe { SetEvent(handle) }
    }

    unsafe extern "win64" fn release_semaphore(
        handle: Handle,
        count: i32,
        previous: *mut i32,
    ) -> i32 {
        wait_trace::event_signalled(handle as usize, calling_site());
        // SAFETY: the program's arguments, passed on unchanged.
        unsafe { ReleaseSemaphore(handle, count, previous) }
    }
}
