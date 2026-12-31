//! Native faults on Windows: an access violation, a stack overflow or a call into a stub Wine has
//! no code for. Wine catches one raised inside a window-procedure callback and unwinds past winit,
//! so the client goes on and dies later, in a panic that says nothing of the fault.
//!
//! [`install`] puts a vectored exception handler ahead of every other one. The faulting thread may
//! hold the heap or have no stack left, so the handler only fills a slot in [`FAULTS`], wakes the
//! reporter thread, which allocates and writes in its place, waits for it at most [`WAIT`], and
//! passes the fault on. It sees a fault before any code that would handle it, so one in the record
//! need not have done harm.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::Path;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::thread::Thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    EXCEPTION_ACCESS_VIOLATION, EXCEPTION_STACK_OVERFLOW, HMODULE, NTSTATUS,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};
use windows_sys::Win32::System::Threading::{GetCurrentThreadId, Sleep};

/// Wine's `EXCEPTION_WINE_STUB`: a call to a function Wine does not implement.
const EXCEPTION_WINE_STUB: NTSTATUS = 0x8000_0100_u32 as NTSTATUS;

/// How many faults get a report of their own; a library that faults and recovers in a loop would
/// otherwise fill the folder and stall its thread each time. Later ones are only recorded.
const REPORTS: usize = 4;

/// How many of the last faults [`recent`] keeps.
const KEPT: usize = 8;

/// The longest a faulting thread waits for its report: it may hold a lock the reporter needs.
const WAIT: Duration = Duration::from_secs(2);

/// One fault, as the handler saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fault {
    code: NTSTATUS,
    /// The instruction that faulted.
    address: usize,
    /// An access violation's kind (0 reads, 1 writes, 8 executes) and the address it touched.
    access: usize,
    target: usize,
    thread: u32,
    /// Since [`install`].
    pub(crate) uptime: Duration,
}

/// A [`Fault`] the handler can store without a lock. `code` is 0 while the slot is empty or being
/// written.
struct Slot {
    code: AtomicI32,
    address: AtomicUsize,
    access: AtomicUsize,
    target: AtomicUsize,
    thread: AtomicU32,
    uptime_ms: AtomicU64,
}

impl Slot {
    const fn empty() -> Slot {
        Slot {
            code: AtomicI32::new(0),
            address: AtomicUsize::new(0),
            access: AtomicUsize::new(0),
            target: AtomicUsize::new(0),
            thread: AtomicU32::new(0),
            uptime_ms: AtomicU64::new(0),
        }
    }

    fn store(&self, f: &Fault) {
        self.code.store(0, Ordering::SeqCst);
        self.address.store(f.address, Ordering::SeqCst);
        self.access.store(f.access, Ordering::SeqCst);
        self.target.store(f.target, Ordering::SeqCst);
        self.thread.store(f.thread, Ordering::SeqCst);
        self.uptime_ms
            .store(f.uptime.as_millis() as u64, Ordering::SeqCst);
        self.code.store(f.code, Ordering::SeqCst);
    }

    fn load(&self) -> Option<Fault> {
        let code = self.code.load(Ordering::SeqCst);
        (code != 0).then(|| Fault {
            code,
            address: self.address.load(Ordering::SeqCst),
            access: self.access.load(Ordering::SeqCst),
            target: self.target.load(Ordering::SeqCst),
            thread: self.thread.load(Ordering::SeqCst),
            uptime: Duration::from_millis(self.uptime_ms.load(Ordering::SeqCst)),
        })
    }
}

/// The last [`KEPT`] faults: fault `n` is in slot `n % KEPT`.
static FAULTS: [Slot; KEPT] = [const { Slot::empty() }; KEPT];
/// How many faults there have been.
static SEEN: AtomicUsize = AtomicUsize::new(0);
/// How many of them the reporter is done with.
static REPORTED: AtomicUsize = AtomicUsize::new(0);
/// What the handler needs, set before it goes in.
static REPORTER: OnceLock<Reporter> = OnceLock::new();

struct Reporter {
    handle: Thread,
    id: u32,
    /// The thread [`install`] ran on.
    main: u32,
    started: Instant,
}

/// Starts the reporter thread, which calls `report` with each of the first [`REPORTS`] faults and
/// its number, from 0, while the thread that faulted waits; then puts the handler in. Once per
/// process, on the main thread.
pub(crate) fn install(report: impl Fn(usize, &Fault) + Send + 'static) {
    let started = Instant::now();
    // SAFETY: no arguments, cannot fail.
    let main = unsafe { GetCurrentThreadId() };
    let reporter = std::thread::Builder::new()
        .name("native-fault".into())
        .spawn(move || {
            REPORTER.get_or_init(|| Reporter {
                handle: std::thread::current(),
                // SAFETY: no arguments, cannot fail.
                id: unsafe { GetCurrentThreadId() },
                main,
                started,
            });
            for (n, slot) in FAULTS.iter().enumerate().take(REPORTS) {
                let fault = loop {
                    match slot.load() {
                        Some(fault) => break fault,
                        None => std::thread::park(),
                    }
                };
                report(n, &fault);
                REPORTED.store(n + 1, Ordering::SeqCst);
            }
        });
    if reporter.is_ok() {
        while REPORTER.get().is_none() {
            std::thread::yield_now();
        }
        // SAFETY: `on_exception` has the handler's signature and lives as long as the process.
        unsafe { AddVectoredExceptionHandler(1, Some(on_exception)) };
    }
}

/// The last faults, oldest first, each with its time and place, for the panic report.
pub(crate) fn recent() -> Vec<String> {
    let seen = SEEN.load(Ordering::SeqCst);
    (seen.saturating_sub(KEPT)..seen)
        .filter_map(|n| FAULTS[n % KEPT].load())
        .map(|f| {
            format!(
                "{} at {}, thread {}, {:.1} s after launch",
                f.what(),
                f.place(),
                f.thread_name(),
                f.uptime.as_secs_f64()
            )
        })
        .collect()
}

/// Runs on the faulting thread, on what stack it has left: no allocation, no lock.
unsafe extern "system" fn on_exception(info: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: the system passes a valid record for the length of the call.
    let record = unsafe { &*(*info).ExceptionRecord };
    let code = record.ExceptionCode;
    if !matches!(
        code,
        EXCEPTION_ACCESS_VIOLATION | EXCEPTION_STACK_OVERFLOW | EXCEPTION_WINE_STUB
    ) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let Some(reporter) = REPORTER.get() else {
        return EXCEPTION_CONTINUE_SEARCH;
    };
    // SAFETY: no arguments, cannot fail.
    let thread = unsafe { GetCurrentThreadId() };
    let n = SEEN.fetch_add(1, Ordering::SeqCst);
    FAULTS[n % KEPT].store(&Fault {
        code,
        address: record.ExceptionAddress as usize,
        access: record.ExceptionInformation[0],
        target: record.ExceptionInformation[1],
        thread,
        uptime: reporter.started.elapsed(),
    });
    // The reporter's own fault has nobody to wait for.
    if thread == reporter.id {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    reporter.handle.unpark();
    if n < REPORTS {
        wait_until(|| REPORTED.load(Ordering::SeqCst) > n, WAIT);
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// Blocks this thread until `done`, at most about `limit`. The clock decides, not a count of
/// sleeps: a `Sleep(1)` lasts a whole timer tick, about 15.6 ms by default on Windows.
fn wait_until(done: impl Fn() -> bool, limit: Duration) {
    let from = Instant::now();
    while !done() && from.elapsed() < limit {
        // SAFETY: only blocks this thread.
        unsafe { Sleep(1) };
    }
}

impl Fault {
    /// What happened: `access violation writing 0x10`.
    pub(crate) fn what(&self) -> String {
        match self.code {
            EXCEPTION_ACCESS_VIOLATION => {
                let verb = match self.access {
                    0 => "reading",
                    1 => "writing",
                    _ => "executing",
                };
                format!("access violation {verb} {:#x}", self.target)
            }
            EXCEPTION_STACK_OVERFLOW => "stack overflow".to_owned(),
            _ => "call to a function Wine does not implement".to_owned(),
        }
    }

    /// Where: the address, and the module it is in with the offset there, since a module's base
    /// moves between runs.
    pub(crate) fn place(&self) -> String {
        match module_of(self.address) {
            Some((name, base)) => {
                format!("{:#x} ({name}+{:#x})", self.address, self.address - base)
            }
            None => format!("{:#x} (in no module)", self.address),
        }
    }

    /// `main`, or the thread's id.
    pub(crate) fn thread_name(&self) -> String {
        match REPORTER.get() {
            Some(r) if r.main == self.thread => "main".to_owned(),
            _ => self.thread.to_string(),
        }
    }
}

/// The file name and base address of the module `address` is in.
fn module_of(address: usize) -> Option<(String, usize)> {
    let mut module: HMODULE = std::ptr::null_mut();
    let mut path = [0u16; 1024];
    // SAFETY: with FROM_ADDRESS the name is an address, never read as a string; `module` and `path`
    // outlive the calls, and the length passed is `path`'s.
    let len = unsafe {
        let flags =
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        if GetModuleHandleExW(flags, address as *const u16, &mut module) == 0 {
            return None;
        }
        GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32)
    };
    let path = OsString::from_wide(&path[..len as usize]);
    let name = Path::new(&path).file_name()?.to_string_lossy().into_owned();
    Some((name, module as usize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    use windows_sys::Win32::System::Diagnostics::Debug::{
        RaiseException, EXCEPTION_CONTINUE_EXECUTION,
    };

    /// The thread inside [`raise`], whose exception [`swallow`] resumes; a failed assertion's panic
    /// is an exception too, and has to unwind.
    static RAISING: AtomicU32 = AtomicU32::new(0);

    /// Stands in for Wine's `user_callback_handler`: it swallows a raised fault, so the test goes on.
    unsafe extern "system" fn swallow(_: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: no arguments, cannot fail.
        if RAISING.load(Ordering::SeqCst) == unsafe { GetCurrentThreadId() } {
            EXCEPTION_CONTINUE_EXECUTION
        } else {
            EXCEPTION_CONTINUE_SEARCH
        }
    }

    /// Raises `code`: an access violation writes `touched`. Wine reads a stub's two arguments as
    /// a library's and a function's name, so they stay null and an ordinal.
    fn raise(code: NTSTATUS, touched: usize) {
        let info = [usize::from(code == EXCEPTION_ACCESS_VIOLATION), touched];
        // SAFETY: `swallow` resumes the exception, and `info` outlives the call.
        unsafe {
            RAISING.store(GetCurrentThreadId(), Ordering::SeqCst);
            RaiseException(code as u32, 0, 2, info.as_ptr());
        }
        RAISING.store(0, Ordering::SeqCst);
    }

    /// 200 one-tick sleeps would take about 3 s.
    #[test]
    fn a_report_that_never_comes_holds_the_thread_for_the_limit_alone() {
        let from = Instant::now();
        wait_until(|| false, Duration::from_millis(200));
        let held = from.elapsed();
        assert!(
            (200..1_500).contains(&held.as_millis()),
            "held for {held:?}"
        );
    }

    /// One test for the whole contract, since the handler and its record are the process's.
    #[test]
    fn a_swallowed_fault_is_reported_before_its_thread_goes_on() {
        let (tx, reports) = mpsc::channel();
        install(move |n, fault| {
            let _ = tx.send((n, fault.what(), fault.place(), fault.thread_name()));
        });
        // SAFETY: `swallow` has the handler's signature; last in the chain, it runs after ours.
        unsafe { AddVectoredExceptionHandler(0, Some(swallow)) };

        // Another exception is none of ours (a C++ `throw`).
        raise(0xE06D_7363_u32 as NTSTATUS, 0);
        assert!(recent().is_empty(), "{:?}", recent());

        for (n, code, what) in [
            (
                0,
                EXCEPTION_ACCESS_VIOLATION,
                "access violation writing 0x10",
            ),
            (1, EXCEPTION_STACK_OVERFLOW, "stack overflow"),
            (
                2,
                EXCEPTION_WINE_STUB,
                "call to a function Wine does not implement",
            ),
        ] {
            raise(code, 0x10);
            // Already there when the faulting thread goes on.
            let (number, said, place, thread) = reports.try_recv().expect("a report");
            assert_eq!((number, said.as_str()), (n, what));
            assert_eq!(thread, "main", "the thread that called `install`");
            // `RaiseException` itself is the faulting instruction, in a system library.
            assert!(place.contains(".dll+0x"), "{place}");
        }
        let kept = recent();
        assert_eq!(kept.len(), 3, "{kept:?}");
        assert!(
            kept[0].starts_with("access violation writing 0x10 at 0x")
                && kept[0].contains(", thread main, "),
            "{kept:?}"
        );

        // A loop of them fills neither the folder nor the record, and the newest are kept.
        for touched in 0..20 {
            raise(EXCEPTION_ACCESS_VIOLATION, touched);
        }
        assert_eq!(reports.try_iter().count(), REPORTS - 3);
        let kept = recent();
        assert_eq!(kept.len(), KEPT, "{kept:?}");
        assert!(kept[KEPT - 1].contains("writing 0x13 "), "{kept:?}");
    }
}
