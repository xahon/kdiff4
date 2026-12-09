use std::process::Child;


/// Installs the process-wide Ctrl+C and termination handler so a CLI launcher or standalone Open window exits immediately on abnormal stop instead of leaving the GUI running.
pub fn install() {
    platform::install();
}


/// Ties a newly started window process to the waiting launcher. Dropping it kills the window; calling `release` detaches the window so it keeps running after this launcher finishes normally.
pub struct ChildGuard {
    child: Option<Child>,
    #[cfg(windows)]
    job: platform::JobHandle,
}


impl ChildGuard {
    pub fn new(child: Child) -> Self {
        let pid = child.id();
        #[cfg(windows)]
        let job = platform::attach_job(&child);
        platform::set_child_pid(pid);
        Self {
            child: Some(child),
            #[cfg(windows)]
            job,
        }
    }

    pub fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("Interrupt: child guard already released")
    }

    /// Disarms the guard so the window keeps running after this launcher exits cleanly.
    pub fn release(mut self) -> Child {
        let child = self.child.take().expect("Interrupt: child guard already released");
        #[cfg(windows)]
        platform::release_job(&mut self.job);
        platform::clear_child_pid(child.id());
        child
    }
}


impl Drop for ChildGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        platform::clear_child_pid(child.id());
        let _ = child.kill();
        let _ = child.wait();
        #[cfg(windows)]
        platform::close_job(&mut self.job);
    }
}


#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::ptr;
    use std::sync::atomic::{AtomicU32, Ordering};

    type Handle = *mut c_void;

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    static CHILD_PID: AtomicU32 = AtomicU32::new(0);


    pub(super) struct JobHandle(Handle);


    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }


    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }


    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }


    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
        fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
        fn ExitProcess(exit_code: u32) -> !;
        fn CloseHandle(handle: Handle) -> i32;
        fn CreateJobObjectW(security_attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, info_class: u32, info: *mut c_void, info_length: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    }


    pub(super) fn install() {
        // SAFETY: `handle_ctrl` matches the Win32 `PHANDLER_ROUTINE` ABI and touches only atomics and kernel32 APIs.
        unsafe { SetConsoleCtrlHandler(Some(handle_ctrl), 1) };
    }


    pub(super) fn set_child_pid(pid: u32) {
        CHILD_PID.store(pid, Ordering::Release);
    }


    pub(super) fn clear_child_pid(pid: u32) {
        let _ = CHILD_PID.compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Acquire);
    }


    /// Assigns `child` to a Job Object configured to kill it if this launcher terminates abruptly (for example via TerminateProcess from a terminal emulator).
    pub(super) fn attach_job(child: &Child) -> JobHandle {
        // SAFETY: Null security attributes and a null name create a default unnamed Job Object.
        let job = unsafe { CreateJobObjectW(ptr::null_mut(), ptr::null()) };
        if job.is_null() {
            return JobHandle(ptr::null_mut());
        }
        if !set_kill_on_close(job, true) {
            // SAFETY: `job` is a valid non-null handle returned by `CreateJobObjectW`.
            unsafe { CloseHandle(job) };
            return JobHandle(ptr::null_mut());
        }
        let process = child.as_raw_handle();
        // SAFETY: `job` is a valid Job Object handle and `process` is `child`'s live Win32 process handle.
        if unsafe { AssignProcessToJobObject(job, process) } == 0 {
            let _ = set_kill_on_close(job, false);
            // SAFETY: `job` is a valid non-null handle returned by `CreateJobObjectW`.
            unsafe { CloseHandle(job) };
            return JobHandle(ptr::null_mut());
        }
        JobHandle(job)
    }


    pub(super) fn release_job(handle: &mut JobHandle) {
        let job = std::mem::replace(&mut handle.0, ptr::null_mut());
        if job.is_null() {
            return;
        }
        let _ = set_kill_on_close(job, false);
        // SAFETY: `job` is a valid non-null handle owned by `JobHandle` and is closed once here.
        unsafe { CloseHandle(job) };
    }


    pub(super) fn close_job(handle: &mut JobHandle) {
        let job = std::mem::replace(&mut handle.0, ptr::null_mut());
        if job.is_null() {
            return;
        }
        // SAFETY: `job` is a valid non-null handle owned by `JobHandle` and is closed once here.
        unsafe { CloseHandle(job) };
    }


    fn set_kill_on_close(job: Handle, enabled: bool) -> bool {
        // SAFETY: `JobObjectExtendedLimitInformation` is a plain C struct of integers where all-zeros is valid.
        let mut info: JobObjectExtendedLimitInformation = unsafe { zeroed() };
        if enabled {
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        let length = size_of::<JobObjectExtendedLimitInformation>() as u32;
        // SAFETY: `job` is a valid Job Object handle and `info` points to `length` initialized bytes matching `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
        unsafe { SetInformationJobObject(job, JOB_OBJECT_EXTENDED_LIMIT_INFORMATION, (&mut info as *mut JobObjectExtendedLimitInformation).cast(), length) != 0 }
    }


    fn terminate_process(pid: u32) {
        // SAFETY: `OpenProcess` takes integer arguments by value and returns null on failure.
        let process = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if process.is_null() {
            return;
        }
        // SAFETY: `process` is a valid process handle opened with `PROCESS_TERMINATE`.
        unsafe {
            TerminateProcess(process, STATUS_CONTROL_C_EXIT);
            CloseHandle(process);
        }
    }


    unsafe extern "system" fn handle_ctrl(ctrl_type: u32) -> i32 {
        match ctrl_type {
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT => {
                let pid = CHILD_PID.swap(0, Ordering::AcqRel);
                if pid != 0 {
                    terminate_process(pid);
                }
                // SAFETY: Abnormal stop requested by the terminal; exiting immediately skips shutdown hooks and prevents late terminal output.
                unsafe { ExitProcess(STATUS_CONTROL_C_EXIT) };
            }
            _ => 0,
        }
    }


    #[cfg(test)]
    pub(super) fn tracked_child_pid() -> u32 {
        CHILD_PID.load(Ordering::Acquire)
    }


    #[cfg(test)]
    pub(super) fn has_job(handle: &JobHandle) -> bool {
        !handle.0.is_null()
    }
}


#[cfg(unix)]
mod platform {
    use std::ffi::c_int;
    use std::sync::atomic::{AtomicU32, Ordering};

    const SIGINT: c_int = 2;
    const SIGKILL: c_int = 9;
    const SIGTERM: c_int = 15;

    static CHILD_PID: AtomicU32 = AtomicU32::new(0);


    unsafe extern "C" {
        fn signal(sig: c_int, handler: extern "C" fn(c_int)) -> usize;
        fn kill(pid: c_int, sig: c_int) -> c_int;
        fn _exit(status: c_int) -> !;
    }


    pub(super) fn install() {
        // SAFETY: `handle_signal` uses only async-signal-safe operations (atomic swap, `kill`, `_exit`).
        unsafe {
            signal(SIGINT, handle_signal);
            signal(SIGTERM, handle_signal);
        }
    }


    pub(super) fn set_child_pid(pid: u32) {
        CHILD_PID.store(pid, Ordering::Release);
    }


    pub(super) fn clear_child_pid(pid: u32) {
        let _ = CHILD_PID.compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Acquire);
    }


    extern "C" fn handle_signal(sig: c_int) {
        let pid = CHILD_PID.swap(0, Ordering::AcqRel);
        if pid != 0 && let Ok(pid) = c_int::try_from(pid) {
            // SAFETY: `kill` is async-signal-safe and `pid` is a positive child process id started by this launcher.
            unsafe { kill(pid, SIGKILL) };
        }
        // SAFETY: `_exit` is async-signal-safe and terminates immediately with the standard 128 + signal exit code.
        unsafe { _exit(128 + sig) };
    }


    #[cfg(test)]
    pub(super) fn tracked_child_pid() -> u32 {
        CHILD_PID.load(Ordering::Acquire)
    }
}


#[cfg(not(any(windows, unix)))]
mod platform {
    pub(super) fn install() {}
    pub(super) fn set_child_pid(_pid: u32) {}
    pub(super) fn clear_child_pid(_pid: u32) {}
    #[cfg(test)]
    pub(super) fn tracked_child_pid() -> u32 { 0 }
}


#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::sync::Mutex;

    use super::*;

    static CHILD_PID_LOCK: Mutex<()> = Mutex::new(());


    fn spawn_waiter() -> Child {
        #[cfg(windows)]
        {
            Command::new("cmd")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        }
        #[cfg(unix)]
        {
            Command::new("sleep").arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        }
    }


    #[test]
    fn dropping_child_guard_kills_the_child_and_clears_its_pid() {
        let _lock = CHILD_PID_LOCK.lock().unwrap();
        let mut guard = ChildGuard::new(spawn_waiter());
        let pid = guard.child_mut().id();
        assert_eq!(platform::tracked_child_pid(), pid);
        #[cfg(windows)]
        assert!(platform::has_job(&guard.job));
        drop(guard);
        assert_eq!(platform::tracked_child_pid(), 0);
    }


    #[test]
    fn releasing_child_guard_disarms_it_and_leaves_the_child_running() {
        let _lock = CHILD_PID_LOCK.lock().unwrap();
        let mut guard = ChildGuard::new(spawn_waiter());
        let pid = guard.child_mut().id();
        assert_eq!(platform::tracked_child_pid(), pid);
        #[cfg(windows)]
        assert!(platform::has_job(&guard.job));
        let mut child = guard.release();
        assert_eq!(platform::tracked_child_pid(), 0);
        assert!(child.try_wait().unwrap().is_none(), "released child must stay alive after the job handle closes");
        let _ = child.kill();
        let _ = child.wait();
    }


    #[cfg(windows)]
    #[test]
    fn closing_an_armed_job_kills_the_attached_child() {
        let mut child = spawn_waiter();
        assert!(child.try_wait().unwrap().is_none());
        let mut job = platform::attach_job(&child);
        assert!(platform::has_job(&job));
        platform::close_job(&mut job);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while child.try_wait().unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline, "closing the armed job handle did not terminate the child");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
