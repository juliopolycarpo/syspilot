//! Process start and stop notifications from a real-time ETW session.

use std::ffi::c_void;
use std::io;
use std::mem::{offset_of, size_of};
use std::ptr::null;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{Builder, JoinHandle};

use syspilot_proto::Instance;
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_SUCCESS, WIN32_ERROR};
use windows_sys::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, EVENT_CONTROL_CODE_ENABLE_PROVIDER,
    EVENT_RECORD, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_LOGFILEW_0,
    EVENT_TRACE_LOGFILEW_1, EVENT_TRACE_NO_PER_PROCESSOR_BUFFERING, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, EnableTraceEx2, OpenTraceW, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_REAL_TIME, PROCESSTRACE_HANDLE, ProcessTrace, StartTraceW,
    WNODE_FLAG_TRACED_GUID,
};
use windows_sys::core::GUID;

const KERNEL_PROCESS: GUID = GUID::from_u128(0x22fb2cd6_0e7b_422b_a0c7_2fad1fd0e716);
const LOST_EVENT: GUID = GUID::from_u128(0x6a399ae0_4bc6_4de9_870b_3657f8947e7e);
const PROCESS_KEYWORD: u64 = 0x10;
const PROCESS_START: u16 = 1;
const PROCESS_STOP: u16 = 2;

type NotifyProcess = dyn Fn(u32, u64, bool) + Send + Sync;

type NotifyProblem = dyn Fn(bool) + Send + Sync;

struct CallbackContext {
    process: Arc<NotifyProcess>,
    problem: Arc<NotifyProblem>,
    closing: AtomicBool,
}

pub struct ProcessWatch {
    _session: Session,
    consumer: Consumer,
    worker: Option<JoinHandle<()>>,
    // Kept alive until ProcessTrace has returned, even during shutdown.
    callback: Arc<CallbackContext>,
}

impl ProcessWatch {
    /// Starts a session for an instance whose pipe the caller already owns.
    ///
    /// Calls notify with the target PID, creation FILETIME and whether the
    /// process started. Consumers still need to validate a process handle.
    /// Calls problem with false when ETW reports a lost event or buffer and
    /// true when the consumer stops unexpectedly.
    pub fn start(
        instance: &Instance,
        notify: Arc<NotifyProcess>,
        problem: Arc<NotifyProblem>,
    ) -> io::Result<Self> {
        let mut session = Session::start(instance)?;
        let callback =
            Arc::new(CallbackContext { process: notify, problem, closing: AtomicBool::new(false) });
        let mut logfile = EVENT_TRACE_LOGFILEW {
            LoggerName: session.name.as_mut_ptr(),
            Anonymous1: EVENT_TRACE_LOGFILEW_0 {
                ProcessTraceMode: PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD,
            },
            Anonymous2: EVENT_TRACE_LOGFILEW_1 { EventRecordCallback: Some(process_event) },
            Context: Arc::as_ptr(&callback).cast_mut().cast::<c_void>(),
            ..Default::default()
        };
        // SAFETY: logfile contains a live terminated session name and callback context.
        let handle = unsafe { OpenTraceW(&raw mut logfile) };
        if handle.Value == u64::MAX {
            return Err(io::Error::last_os_error());
        }
        let consumer = Consumer(handle);
        // SAFETY: session is live and the provider GUID is valid.
        check_trace(unsafe {
            EnableTraceEx2(
                session.handle,
                &KERNEL_PROCESS,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER,
                0,
                PROCESS_KEYWORD,
                0,
                0,
                null(),
            )
        })?;
        let worker_callback = Arc::clone(&callback);
        let worker = Builder::new().name("process-watch".into()).spawn(move || {
            // SAFETY: the consumer is kept alive until shutdown, which cancels
            // ProcessTrace with CloseTrace before joining this thread.
            unsafe { ProcessTrace(&raw const handle, 1, null(), null()) };
            if !worker_callback.closing.load(Ordering::Acquire) {
                (worker_callback.problem)(true);
            }
        })?;
        Ok(Self { _session: session, consumer, worker: Some(worker), callback })
    }
}

impl Drop for ProcessWatch {
    fn drop(&mut self) {
        // Closing the consumer wakes ProcessTrace. It can deliver callbacks
        // from queued buffers until it returns.
        self.callback.closing.store(true, Ordering::Release);
        self.consumer.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Consumer(PROCESSTRACE_HANDLE);

impl Consumer {
    fn close(&mut self) {
        if self.0.Value != u64::MAX {
            let handle = std::mem::replace(&mut self.0, PROCESSTRACE_HANDLE { Value: u64::MAX });
            // SAFETY: OpenTraceW issued this handle, and CloseTrace permits
            // concurrent use by ProcessTrace in real-time mode.
            unsafe { CloseTrace(handle) };
        }
    }
}

impl Drop for Consumer {
    fn drop(&mut self) {
        self.close();
    }
}

struct Session {
    handle: CONTROLTRACE_HANDLE,
    name: Vec<u16>,
}

impl Session {
    fn start(instance: &Instance) -> io::Result<Self> {
        let name: Vec<_> = format!("{instance}.ProcessWatch").encode_utf16().chain([0]).collect();
        let mut handle = CONTROLTRACE_HANDLE::default();
        let mut properties = TraceProperties::new();
        // SAFETY: name is terminated and properties has room for its copy.
        let result =
            unsafe { StartTraceW(&raw mut handle, name.as_ptr(), (&raw mut properties).cast()) };
        if result == ERROR_ALREADY_EXISTS {
            // The caller owns the instance pipe, so a session of this name
            // can only have been left behind by a previous service run.
            let mut stale = TraceProperties::new();
            // SAFETY: the zero handle selects the live, terminated name.
            check_trace(unsafe {
                ControlTraceW(
                    CONTROLTRACE_HANDLE::default(),
                    name.as_ptr(),
                    (&raw mut stale).cast(),
                    EVENT_TRACE_CONTROL_STOP,
                )
            })?;
            properties = TraceProperties::new();
            // SAFETY: same valid storage and name as above.
            check_trace(unsafe {
                StartTraceW(&raw mut handle, name.as_ptr(), (&raw mut properties).cast())
            })?;
        } else {
            check_trace(result)?;
        }
        Ok(Self { handle, name })
    }

    fn stop(&mut self) {
        if self.handle.Value != 0 {
            let handle = std::mem::take(&mut self.handle);
            let mut properties = TraceProperties::new();
            // SAFETY: handle is the trace controller and properties has storage
            // for the header and returned session name.
            unsafe {
                ControlTraceW(
                    handle,
                    self.name.as_ptr(),
                    (&raw mut properties).cast(),
                    EVENT_TRACE_CONTROL_STOP,
                )
            };
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

/// ETW reads and writes the trailing logger name using LoggerNameOffset.
#[repr(C)]
struct TraceProperties {
    header: EVENT_TRACE_PROPERTIES,
    name: [u16; 1024],
}

impl TraceProperties {
    fn new() -> Self {
        let mut properties = Self {
            header: EVENT_TRACE_PROPERTIES {
                BufferSize: 8,
                MinimumBuffers: 4,
                MaximumBuffers: 16,
                LogFileMode: EVENT_TRACE_REAL_TIME_MODE | EVENT_TRACE_NO_PER_PROCESSOR_BUFFERING,
                FlushTimer: 1,
                LoggerNameOffset: u32::try_from(offset_of!(Self, name)).unwrap_or_default(),
                ..Default::default()
            },
            name: [0; 1024],
        };
        properties.header.Wnode.BufferSize = u32::try_from(size_of::<Self>()).unwrap_or_default();
        properties.header.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        properties.header.Wnode.ClientContext = 1;
        properties
    }
}

fn check_trace(code: WIN32_ERROR) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(i32::from_ne_bytes(code.to_ne_bytes())))
    }
}

unsafe extern "system" fn process_event(record: *mut EVENT_RECORD) {
    // SAFETY: ETW passes an event record valid for the duration of the callback.
    let Some(record) = (unsafe { record.as_ref() }) else { return };
    // SAFETY: start passed this context to OpenTraceW and the worker owns an
    // Arc until ProcessTrace returns.
    let Some(callback) = (unsafe { record.UserContext.cast::<CallbackContext>().as_ref() }) else {
        return;
    };
    let descriptor = record.EventHeader.EventDescriptor;
    let provider = record.EventHeader.ProviderId;
    if same_provider(&provider, &LOST_EVENT) {
        // ETW delivers these notifications before events in the next buffer.
        // https://learn.microsoft.com/en-us/windows/win32/etw/rt-lostevent
        if matches!(descriptor.Opcode, 32 | 33) {
            (callback.problem)(false);
        }
        return;
    }
    if !same_provider(&provider, &KERNEL_PROCESS) || record.UserData.is_null() {
        return;
    }
    // SAFETY: ETW supplies UserDataLength bytes until the callback returns.
    let payload = unsafe {
        std::slice::from_raw_parts(record.UserData.cast::<u8>(), usize::from(record.UserDataLength))
    };
    if let Some((pid, created, started)) =
        process_change(descriptor.Id, descriptor.Version, payload)
    {
        (callback.process)(pid, created, started);
    }
}

fn same_provider(first: &GUID, second: &GUID) -> bool {
    first.data1 == second.data1
        && first.data2 == second.data2
        && first.data3 == second.data3
        && first.data4 == second.data4
}

fn process_change(id: u16, version: u8, payload: &[u8]) -> Option<(u32, u64, bool)> {
    // The provider manifest puts an extra 64-bit process sequence number
    // between ProcessID and CreateTime on newer start and stop events.
    let (created_offset, started) = match (id, version) {
        (PROCESS_START, 0..=2) => (4, true),
        (PROCESS_START, 3..=4) => (12, true),
        (PROCESS_STOP, 0..=1) => (4, false),
        (PROCESS_STOP, 2) => (12, false),
        _ => return None,
    };
    let pid = u32::from_le_bytes(payload.get(..4)?.try_into().ok()?);
    let created =
        u64::from_le_bytes(payload.get(created_offset..created_offset + 8)?.try_into().ok()?);
    (pid != 0 && created != 0).then_some((pid, created, started))
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::AsRawHandle;
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;

    use super::*;

    #[test]
    fn decodes_start_and_stop_versions() {
        let pid = 5432u32;
        let created = 123_456_789_987u64;
        let mut payload = [0; 20];
        payload[..4].copy_from_slice(&pid.to_le_bytes());
        payload[4..12].copy_from_slice(&created.to_le_bytes());
        for (id, version, started) in [(1, 0, true), (1, 2, true), (2, 1, false)] {
            assert_eq!(process_change(id, version, &payload), Some((pid, created, started)));
        }
        payload[12..20].copy_from_slice(&created.to_le_bytes());
        for (id, version, started) in [(1, 3, true), (1, 4, true), (2, 2, false)] {
            assert_eq!(process_change(id, version, &payload), Some((pid, created, started)));
        }
        assert_eq!(process_change(1, 4, &payload[..19]), None);
        assert_eq!(process_change(1, 4, &[0; 20]), None);
        assert_eq!(process_change(1, 5, &payload), None);
        assert_eq!(process_change(6, 0, &payload), None);
    }

    #[test]
    fn trace_status_returns_the_original_win32_code() {
        assert!(check_trace(ERROR_SUCCESS).is_ok());
        assert_eq!(
            check_trace(ERROR_ALREADY_EXISTS).unwrap_err().raw_os_error(),
            i32::try_from(ERROR_ALREADY_EXISTS).ok()
        );
    }

    #[test]
    fn trace_properties_reserve_an_output_buffer_for_the_name() {
        let properties = TraceProperties::new();
        assert_eq!(
            usize::try_from(properties.header.LoggerNameOffset),
            Ok(offset_of!(TraceProperties, name))
        );
        assert_eq!(
            usize::try_from(properties.header.Wnode.BufferSize),
            Ok(size_of::<TraceProperties>())
        );
    }

    #[derive(Debug, PartialEq, Eq)]
    enum WatchSignal {
        Changed(u32, u64, bool),
        Problem(bool),
    }

    struct FakeProcessNotifications(mpsc::Receiver<WatchSignal>);

    impl FakeProcessNotifications {
        fn new() -> (Self, Arc<NotifyProcess>, Arc<NotifyProblem>) {
            let (sent, received) = mpsc::channel();
            let process_sent = sent.clone();
            let process = Arc::new(move |pid, created, started| {
                let _ = process_sent.send(WatchSignal::Changed(pid, created, started));
            });
            let problem = Arc::new(move |failed| {
                let _ = sent.send(WatchSignal::Problem(failed));
            });
            (Self(received), process, problem)
        }
    }

    #[test]
    fn dispatches_real_time_loss_separately_from_process_changes() {
        let (signals, process, problem) = FakeProcessNotifications::new();
        let mut callback = CallbackContext { process, problem, closing: AtomicBool::new(false) };
        let mut record =
            EVENT_RECORD { UserContext: (&raw mut callback).cast(), ..Default::default() };
        for opcode in [32, 33] {
            record.EventHeader.ProviderId = LOST_EVENT;
            record.EventHeader.EventDescriptor.Opcode = opcode;
            // SAFETY: The event and callback context live through each call.
            unsafe { process_event(&raw mut record) };
        }
        record.EventHeader.ProviderId = KERNEL_PROCESS;
        // SAFETY: Same live event and context as above.
        unsafe { process_event(&raw mut record) };
        assert_eq!(
            signals.0.try_iter().collect::<Vec<_>>(),
            [WatchSignal::Problem(false), WatchSignal::Problem(false)]
        );
    }

    #[test]
    fn reports_termination_when_windows_stops_the_trace() {
        let instance =
            Instance::named(&format!("SysPilot-Test.WatchStop.{}", std::process::id())).unwrap();
        let (signals, process, problem) = FakeProcessNotifications::new();
        let mut watch = ProcessWatch::start(&instance, process, problem)
            .expect("(process watch): expected an elevated shell and a real-time session");
        watch._session.stop();
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let signal = signals.0.recv_timeout(until.saturating_duration_since(Instant::now())).unwrap_or_else(|error| {
                panic!("(process watch): expected termination after the session stopped | received {error}")
            });
            if signal == WatchSignal::Problem(true) {
                break;
            }
        }
    }

    #[test]
    fn watch_reports_process_identity_at_start_and_exit() {
        let instance =
            Instance::named(&format!("SysPilot-Test.Watch.{}", std::process::id())).unwrap();
        let (sent, received) = mpsc::channel();
        let (reported, problems) = mpsc::channel();
        let watch = ProcessWatch::start(
            &instance,
            Arc::new(move |pid, created, started| {
                let _ = sent.send((pid, created, started));
            }),
            Arc::new(move |problem| {
                let _ = reported.send(problem);
            }),
        )
        .expect("(process watch): expected an elevated shell and a real-time session");
        let mut child = Command::new("cmd.exe").args(["/d", "/c", "exit"]).spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: the Child owns the process handle even after the wait.
        let read = unsafe {
            GetProcessTimes(
                child.as_raw_handle(),
                &raw mut created,
                &raw mut exited,
                &raw mut kernel,
                &raw mut user,
            )
        };
        assert_ne!(read, 0, "(process times): expected creation time for PID {pid}");
        let created = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        let until = Instant::now() + Duration::from_secs(10);
        let mut seen = [false; 2];
        while !seen.iter().all(|value| *value) {
            let event = received.recv_timeout(until.saturating_duration_since(Instant::now())).unwrap_or_else(|error| {
                panic!("(process watch): expected start and stop for PID {pid} | received {seen:?} then {error}")
            });
            if event.0 == pid {
                assert_eq!(
                    event.1, created,
                    "(process watch): expected creation time for PID {pid}"
                );
                seen[usize::from(event.2)] = true;
            }
        }
        drop(watch);
        assert_eq!(problems.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
}
