//! `LEONIDA_PROFILE=<seconds>`: a sampling profiler. Every ~5 ms each other thread is paused, its registers read and
//! it is resumed; on every 4th round the top of its stack is copied too and walked afterwards. Every that many
//! seconds the counts are written to `profile.txt` in the trace folder (see `profile.rs` for what it holds).
//!
//! While a thread is paused it may own any lock, the heap's among them, so between `SuspendThread` and
//! `ResumeThread` this code only reads registers and copies memory into buffers allocated beforehand. Everything
//! else (counting, symbol lookup, files) happens after the resume.

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows_sys::Wdk::System::Threading::NtQueryInformationThread;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HMODULE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, GetThreadContext, ReadProcessMemory, RtlLookupFunctionEntry, RtlVirtualUnwind,
    SYMBOL_INFO, SYMOPT_DEFERRED_LOADS, SYMOPT_NO_PROMPTS, SYMOPT_UNDNAME, SymFromAddr,
    SymInitializeW, SymLoadModuleExW, SymSetOptions,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleW, GetProcAddress,
};
use windows_sys::Win32::System::ProcessStatus::{
    K32EnumProcessModules, K32GetModuleInformation, MODULEINFO,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, GetThreadDescription, OpenThread, ResumeThread,
    SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION, THREAD_SUSPEND_RESUME,
};

use super::profile::{Classifier, Loc, Profile, is_wait, render};

const INTERVAL: Duration = Duration::from_millis(5);
const REFRESH: Duration = Duration::from_millis(250);
/// One round in this many also walks the stacks.
const WALK_EVERY: u64 = 4;
const FRAMES: usize = 8;
const STACK_COPY: usize = 64 * 1024;
/// Zero bytes after the copy, so that an unwind step reading past it still reads our own memory.
const STACK_SLACK: usize = 64 * 1024;
/// When the copy stops short of the stack's end, frames this close to the end of the copy are not unwound.
const STACK_MARGIN: usize = 16 * 1024;
/// `CONTEXT_CONTROL | CONTEXT_INTEGER` for x64.
const CONTEXT_REGISTERS: u32 = 0x0010_0003;
const WAIT_STUB: usize = 0x18;

const NTDLL_WAITS: &[&str] = &[
    "NtWaitForSingleObject",
    "NtWaitForMultipleObjects",
    "NtDelayExecution",
    "NtWaitForAlertByThreadId",
    "NtRemoveIoCompletion",
    "NtRemoveIoCompletionEx",
    "NtSignalAndWaitForSingleObject",
    "NtWaitForWorkViaWorkerFactory",
    "NtWaitForKeyedEvent",
];
const WIN32U_WAITS: &[&str] = &[
    "NtUserMsgWaitForMultipleObjectsEx",
    "NtUserWaitMessage",
    "NtUserGetMessage",
];

#[repr(C, align(16))]
struct Aligned(CONTEXT);

/// Everything one sample leaves behind, in memory allocated before the thread is paused.
struct Captured {
    context: Box<Aligned>,
    stack: Box<[u8]>,
    /// The thread's stack pointer when it was paused, which the copy starts at.
    origin: usize,
    copied: usize,
    /// The copy reaches the end of the thread's stack.
    complete: bool,
}

enum Outcome {
    Gone,
    Missed,
    Read,
}

struct Target {
    id: u32,
    handle: HANDLE,
    stack_end: usize,
}

#[repr(C)]
struct ThreadBasic {
    status: i32,
    teb: usize,
    process: usize,
    thread: usize,
    affinity: usize,
    priority: i32,
    base_priority: i32,
}

fn stack_end_of(handle: HANDLE) -> usize {
    let mut info: ThreadBasic = ThreadBasic {
        status: 0,
        teb: 0,
        process: 0,
        thread: 0,
        affinity: 0,
        priority: 0,
        base_priority: 0,
    };
    // SAFETY: a thread handle opened with query access and a buffer of the size given.
    let status = unsafe {
        NtQueryInformationThread(
            handle,
            0,
            (&raw mut info).cast::<c_void>(),
            std::mem::size_of::<ThreadBasic>() as u32,
            std::ptr::null_mut(),
        )
    };
    if status < 0 || info.teb == 0 {
        return 0;
    }
    let mut base = 0usize;
    // SAFETY: reads the stack base word of the thread's TEB (NT_TIB.StackBase) into a local.
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            (info.teb + 8) as *const c_void,
            (&raw mut base).cast::<c_void>(),
            8,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 { base } else { 0 }
}

fn start_address_of(handle: HANDLE) -> usize {
    let mut start = 0usize;
    // SAFETY: class 9 is the Win32 start address, a pointer-sized value.
    unsafe {
        NtQueryInformationThread(
            handle,
            9,
            (&raw mut start).cast::<c_void>(),
            std::mem::size_of::<usize>() as u32,
            std::ptr::null_mut(),
        );
    }
    start
}

fn description_of(handle: HANDLE) -> String {
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: on success `text` is a system-allocated wide string, which is copied and freed below.
    unsafe {
        if GetThreadDescription(handle, &mut text) < 0 || text.is_null() {
            return String::new();
        }
        let mut length = 0;
        while *text.add(length) != 0 {
            length += 1;
        }
        let name = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        windows_sys::Win32::Foundation::LocalFree(text.cast());
        name
    }
}

/// Pauses the thread, reads its registers (and, when asked and it is not waiting, the top of its stack) and
/// resumes it. Allocates nothing and takes no lock of this process.
///
/// # Safety
/// `handle` must be a thread of this process opened for suspend, get-context and query access.
unsafe fn take(
    handle: HANDLE,
    stack_end: usize,
    waits: &[(usize, usize, u8)],
    stack: bool,
    out: &mut Captured,
) -> Outcome {
    // SAFETY: the caller's handle.
    if unsafe { SuspendThread(handle) } == u32::MAX {
        return Outcome::Gone;
    }
    out.context.0.ContextFlags = CONTEXT_REGISTERS;
    // SAFETY: the thread is suspended and the context is aligned and writable.
    let got = unsafe { GetThreadContext(handle, &mut out.context.0) } != 0;
    out.copied = 0;
    out.complete = false;
    if got && stack && !is_wait(waits, out.context.0.Rip as usize) {
        let rsp = out.context.0.Rsp as usize;
        let to_end = stack_end.wrapping_sub(rsp);
        let want = if stack_end > rsp && to_end <= STACK_COPY {
            to_end
        } else {
            STACK_COPY
        };
        let mut read = 0usize;
        // SAFETY: copies at most `want` bytes of this process's memory into the buffer, which holds STACK_COPY.
        unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                rsp as *const c_void,
                out.stack.as_mut_ptr().cast::<c_void>(),
                want,
                &mut read,
            );
        }
        out.origin = rsp;
        out.copied = read;
        out.complete = read == want && want == to_end;
    }
    // SAFETY: resumes the thread suspended above.
    unsafe { ResumeThread(handle) };
    if got { Outcome::Read } else { Outcome::Missed }
}

/// Moves registers that point into the copied stack to the same place in the copy.
fn rebase(c: &mut CONTEXT, low: u64, high: u64, delta: u64) {
    for r in [
        &mut c.Rax, &mut c.Rcx, &mut c.Rdx, &mut c.Rbx, &mut c.Rsp, &mut c.Rbp, &mut c.Rsi,
        &mut c.Rdi, &mut c.R8, &mut c.R9, &mut c.R10, &mut c.R11, &mut c.R12, &mut c.R13,
        &mut c.R14, &mut c.R15,
    ] {
        if (low..high).contains(r) {
            *r = r.wrapping_add(delta);
        }
    }
}

/// The return addresses of the captured thread, outward from its instruction pointer, working on the copy of its
/// stack.
fn unwind(captured: &Captured, frames: &mut [usize; FRAMES]) -> usize {
    let mut copy = Aligned(captured.context.0);
    let context = &mut copy.0;
    let buffer = captured.stack.as_ptr() as u64;
    let low = captured.origin as u64;
    let high = low + captured.copied as u64;
    let delta = buffer.wrapping_sub(low);
    let buffer_end = buffer + captured.copied as u64;
    let mut count = 0;
    while count < FRAMES {
        let pc = context.Rip;
        if pc == 0 {
            break;
        }
        frames[count] = pc as usize;
        count += 1;
        rebase(context, low, high, delta);
        let sp = context.Rsp;
        let room = buffer_end.wrapping_sub(sp);
        if sp < buffer || sp >= buffer_end || (!captured.complete && room < STACK_MARGIN as u64) {
            break;
        }
        let mut image_base = 0u64;
        // SAFETY: looks a function up in the loaded modules' tables.
        let entry = unsafe { RtlLookupFunctionEntry(pc, &mut image_base, std::ptr::null_mut()) };
        if entry.is_null() {
            // SAFETY: `sp` lies inside the copy with at least a word to spare (checked above, and the copy is
            // followed by slack).
            context.Rip = unsafe { (sp as *const u64).read_unaligned() };
            context.Rsp = sp + 8;
        } else {
            let mut data: *mut c_void = std::ptr::null_mut();
            let mut frame = 0u64;
            // SAFETY: `entry` came from the lookup above; the registers point into the copy, which is followed
            // by slack for reads past its end.
            unsafe {
                RtlVirtualUnwind(
                    0,
                    image_base,
                    pc,
                    entry,
                    context,
                    &mut data,
                    &mut frame,
                    std::ptr::null_mut(),
                );
            }
        }
        if context.Rsp <= sp {
            break;
        }
    }
    count
}

/// Names for addresses in Leonida's own executable, from its debug symbols found beside it.
struct Symbols {
    ready: Option<bool>,
    exe: (usize, usize),
    buffer: Vec<u64>,
}

const SYMBOL_NAME: usize = 512;

impl Symbols {
    fn new(exe: (usize, usize)) -> Self {
        Symbols {
            ready: None,
            exe,
            buffer: vec![0; (std::mem::size_of::<SYMBOL_INFO>() + SYMBOL_NAME) / 8 + 1],
        }
    }

    fn start(&self) -> bool {
        let Ok(path) = std::env::current_exe() else {
            return false;
        };
        let wide = |p: &std::path::Path| -> Vec<u16> {
            use std::os::windows::ffi::OsStrExt;
            p.as_os_str().encode_wide().chain([0]).collect()
        };
        let search = wide(path.parent().unwrap_or(std::path::Path::new(".")));
        let file = wide(&path);
        // SAFETY: the current process and nul-terminated paths that live through the calls. The search path is the
        // executable's own folder, so no symbol server is used.
        unsafe {
            SymSetOptions(SYMOPT_UNDNAME | SYMOPT_DEFERRED_LOADS | SYMOPT_NO_PROMPTS);
            let process = GetCurrentProcess();
            SymInitializeW(process, search.as_ptr(), 0) != 0
                && SymLoadModuleExW(
                    process,
                    std::ptr::null_mut(),
                    file.as_ptr(),
                    std::ptr::null(),
                    self.exe.0 as u64,
                    self.exe.1 as u32,
                    std::ptr::null(),
                    0,
                ) != 0
        }
    }

    fn resolve(&mut self, address: usize) -> Option<String> {
        if self.ready.is_none() {
            self.ready = Some(self.start());
        }
        if self.ready != Some(true) {
            return None;
        }
        let info = self.buffer.as_mut_ptr().cast::<SYMBOL_INFO>();
        // SAFETY: the buffer is aligned, zeroed or left from an earlier call, and holds the structure plus
        // SYMBOL_NAME bytes for the name.
        unsafe {
            (*info).SizeOfStruct = std::mem::size_of::<SYMBOL_INFO>() as u32;
            (*info).MaxNameLen = SYMBOL_NAME as u32;
            let mut shift = 0u64;
            if SymFromAddr(GetCurrentProcess(), address as u64, &mut shift, info) == 0 {
                return None;
            }
            let length = ((*info).NameLen as usize).min(SYMBOL_NAME);
            let name = std::slice::from_raw_parts((&raw const (*info).Name).cast::<u8>(), length);
            Some(String::from_utf8_lossy(name).into_owned())
        }
    }
}

struct Sampler {
    classifier: Classifier,
    symbols: Symbols,
    profile: Profile,
    targets: Vec<Target>,
    labels: HashMap<u32, String>,
    captured: Captured,
    me: u32,
}

fn module_file(module: HMODULE) -> String {
    let mut name = [0u16; 260];
    // SAFETY: a module handle from the enumeration and a buffer of the size given.
    let length =
        unsafe { GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) } as usize;
    let full = String::from_utf16_lossy(&name[..length.min(name.len())]);
    full.rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_string()
}

fn module_range(module: HMODULE) -> Option<(usize, usize)> {
    let mut info: MODULEINFO = MODULEINFO {
        lpBaseOfDll: std::ptr::null_mut(),
        SizeOfImage: 0,
        EntryPoint: std::ptr::null_mut(),
    };
    // SAFETY: a module handle and a structure of the size given.
    let ok = unsafe {
        K32GetModuleInformation(
            GetCurrentProcess(),
            module,
            &mut info,
            std::mem::size_of::<MODULEINFO>() as u32,
        )
    };
    (ok != 0).then_some((info.lpBaseOfDll as usize, info.SizeOfImage as usize))
}

impl Sampler {
    fn new() -> Self {
        // SAFETY: the executable's own handle.
        let exe = module_range(unsafe { GetModuleHandleW(std::ptr::null()) }).unwrap_or((0, 0));
        let mut classifier = Classifier::default();
        classifier.set_exe(exe.0, exe.1);
        let mut sampler = Sampler {
            classifier,
            symbols: Symbols::new(exe),
            profile: Profile::default(),
            targets: Vec::new(),
            labels: HashMap::new(),
            captured: Captured {
                // SAFETY: an all-zero CONTEXT is a valid value.
                context: Box::new(unsafe { std::mem::zeroed() }),
                stack: vec![0u8; STACK_COPY + STACK_SLACK].into_boxed_slice(),
                origin: 0,
                copied: 0,
                complete: false,
            },
            // SAFETY: reads this thread's id.
            me: unsafe { GetCurrentThreadId() },
        };
        sampler.refresh_modules();
        sampler
    }

    fn refresh_modules(&mut self) {
        let (base, size) = super::IMAGE.lock().map(|i| *i).unwrap_or((0, 0));
        self.classifier.set_image(base, size);
        let mut handles = vec![std::ptr::null_mut::<c_void>(); 1024];
        let mut needed = 0u32;
        // SAFETY: a buffer of the size given.
        let ok = unsafe {
            K32EnumProcessModules(
                GetCurrentProcess(),
                handles.as_mut_ptr(),
                (handles.len() * std::mem::size_of::<HMODULE>()) as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return;
        }
        handles.truncate((needed as usize / std::mem::size_of::<HMODULE>()).min(handles.len()));
        let mut modules = Vec::new();
        for module in handles {
            if let Some((base, size)) = module_range(module) {
                modules.push((base, size, module_file(module).to_lowercase()));
            }
        }
        self.classifier.set_modules(&modules);
        for (library, names) in [("ntdll.dll", NTDLL_WAITS), ("win32u.dll", WIN32U_WAITS)] {
            let wide: Vec<u16> = library.encode_utf16().chain([0]).collect();
            // SAFETY: a nul-terminated name; only modules already loaded are asked about.
            let module = unsafe { GetModuleHandleW(wide.as_ptr()) };
            if module.is_null() {
                continue;
            }
            for name in names {
                let c = [name.as_bytes(), &[0]].concat();
                // SAFETY: a loaded module and a nul-terminated export name.
                let address = unsafe { GetProcAddress(module, c.as_ptr()) };
                if let Some(address) = address {
                    let short = library.trim_end_matches(".dll");
                    self.classifier.add_wait(
                        &format!("{short}!{name}"),
                        address as usize,
                        WAIT_STUB,
                    );
                }
            }
        }
    }

    fn name_of(&mut self, address: usize) -> String {
        let symbols = &mut self.symbols;
        let loc = self
            .classifier
            .classify(address, &mut |a| symbols.resolve(a));
        self.classifier.names.show(loc)
    }

    fn refresh_threads(&mut self) {
        let ids = super::threads::thread_ids();
        self.targets.retain(|t| {
            let alive = ids.contains(&t.id);
            if !alive {
                // SAFETY: a handle this sampler opened.
                unsafe { CloseHandle(t.handle) };
            }
            alive
        });
        for id in ids {
            if id == self.me || self.targets.iter().any(|t| t.id == id) {
                continue;
            }
            // SAFETY: a thread of this process, opened for what is done to it here and closed when it is gone.
            let handle = unsafe {
                OpenThread(
                    THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION,
                    0,
                    id,
                )
            };
            if handle.is_null() {
                continue;
            }
            let stack_end = stack_end_of(handle);
            self.targets.push(Target {
                id,
                handle,
                stack_end,
            });
        }
        let found: Vec<(u32, HANDLE)> = self.targets.iter().map(|t| (t.id, t.handle)).collect();
        for (id, handle) in found {
            let described = description_of(handle);
            let start = self.name_of(start_address_of(handle));
            let label = if described.is_empty() {
                format!("start {start}")
            } else {
                format!("'{described}' start {start}")
            };
            self.labels.insert(id, label);
        }
    }

    fn round(&mut self, walk: bool) {
        let mut gone = Vec::new();
        for index in 0..self.targets.len() {
            let (id, handle, stack_end) = {
                let t = &self.targets[index];
                (t.id, t.handle, t.stack_end)
            };
            // SAFETY: a handle opened by `refresh_threads`.
            let taken = unsafe {
                take(
                    handle,
                    stack_end,
                    &self.classifier.waits,
                    walk,
                    &mut self.captured,
                )
            };
            match taken {
                Outcome::Gone => gone.push(id),
                Outcome::Missed => {}
                Outcome::Read => self.count(id),
            }
        }
        for id in gone {
            if let Some(i) = self.targets.iter().position(|t| t.id == id) {
                // SAFETY: a handle this sampler opened.
                unsafe { CloseHandle(self.targets[i].handle) };
                self.targets.remove(i);
            }
        }
    }

    fn count(&mut self, id: u32) {
        let symbols = &mut self.symbols;
        let mut resolve = |address: usize| symbols.resolve(address);
        let rip = self.captured.context.0.Rip as usize;
        let at = self.classifier.classify(rip, &mut resolve);
        let mut stack = [Loc::Other(0); FRAMES];
        let mut depth = 0;
        if self.captured.copied > 0 {
            let mut frames = [0usize; FRAMES];
            let found = unwind(&self.captured, &mut frames);
            for (i, frame) in frames[..found].iter().enumerate() {
                let address = if i == 0 { *frame } else { frame - 1 };
                stack[i] = self.classifier.classify(address, &mut resolve);
            }
            depth = found;
        }
        self.profile.record(id, at, &stack[..depth]);
    }

    fn write(&self, folder: &std::path::Path, elapsed: f64) {
        let text = render(&self.profile, &self.classifier.names, &self.labels, elapsed);
        let _ = std::fs::write(folder.join("profile.txt"), text);
    }
}

fn run(folder: PathBuf, seconds: u64) {
    let mut sampler = Sampler::new();
    let started = Instant::now();
    let mut refreshed: Option<Instant> = None;
    let mut modules = Instant::now();
    let mut written = Instant::now();
    let mut round = 0u64;
    loop {
        let begun = Instant::now();
        if refreshed.is_none_or(|t| t.elapsed() >= REFRESH) {
            sampler.refresh_threads();
            refreshed = Some(Instant::now());
            if modules.elapsed() >= Duration::from_secs(2) {
                sampler.refresh_modules();
                modules = Instant::now();
            }
        }
        sampler.round(round.is_multiple_of(WALK_EVERY));
        round += 1;
        if written.elapsed() >= Duration::from_secs(seconds) {
            sampler.write(&folder, started.elapsed().as_secs_f64());
            written = Instant::now();
        }
        std::thread::sleep(
            INTERVAL
                .saturating_sub(begun.elapsed())
                .max(Duration::from_millis(1)),
        );
    }
}

/// Starts the sampler when `LEONIDA_PROFILE` is set.
pub fn schedule(folder: PathBuf) {
    let Some(seconds) = std::env::var("LEONIDA_PROFILE")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("leonida-profiler".into())
        .spawn(move || run(folder, seconds.max(1)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn sampling_this_process_counts_a_spinning_thread_as_running_and_a_sleeping_one_as_waiting() {
        let stop = Arc::new(AtomicBool::new(false));
        let spin = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut x = 1u64;
                while !stop.load(Ordering::Relaxed) {
                    x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
                }
                x
            })
        };
        let sleeper = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        let mut sampler = Sampler::new();
        sampler.refresh_threads();
        for round in 0..200u64 {
            sampler.round(round.is_multiple_of(WALK_EVERY));
        }
        stop.store(true, Ordering::Relaxed);
        let _ = spin.join();
        let _ = sleeper.join();
        let busy = sampler
            .profile
            .threads
            .values()
            .filter(|t| t.running * 2 > t.samples && t.walked > 0)
            .count();
        let idle = sampler
            .profile
            .threads
            .values()
            .filter(|t| t.samples > 50 && t.running * 10 < t.samples)
            .count();
        assert!(busy >= 1, "the spinning thread runs");
        assert!(idle >= 1, "the sleeping thread waits");
        let text = render(
            &sampler.profile,
            &sampler.classifier.names,
            &sampler.labels,
            1.0,
        );
        assert!(text.contains("== top 40"));
    }
}
