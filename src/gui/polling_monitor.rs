use crate::driver::{PID_G3_V2_WIRED, PID_G3_V2_WIRELESS, VENDOR_ID_MCHOSE};
use eframe::egui;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const POLL_WINDOW: Duration = Duration::from_secs(5);
const MAX_ACTIVE_GAP: Duration = Duration::from_millis(12);
const MIN_ACTIVE_DURATION: Duration = Duration::from_millis(10);
const MIN_ACTIVE_INTERVALS: u32 = 15;
const STALE_BIT: u32 = 1 << 31;

/// Snapshot of the latest measured polling rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollingReading {
    pub hz: u32,
    pub is_stale: bool,
}

fn encode_reading(reading: Option<PollingReading>) -> u32 {
    match reading {
        None => 0,
        Some(r) => (r.hz & !STALE_BIT) | if r.is_stale { STALE_BIT } else { 0 },
    }
}

fn decode_reading(packed: u32) -> Option<PollingReading> {
    let hz = packed & !STALE_BIT;
    if hz == 0 {
        None
    } else {
        Some(PollingReading {
            hz,
            is_stale: (packed & STALE_BIT) != 0,
        })
    }
}

/// Checks whether a Windows Raw Input device path belongs to a supported MCHOSE G3 V2 device.
pub fn is_mchose_raw_device_path(path: &str) -> bool {
    let upper = path.to_ascii_uppercase();
    let vid_tag = format!("VID_{VENDOR_ID_MCHOSE:04X}");
    let pid_wired = format!("PID_{PID_G3_V2_WIRED:04X}");
    let pid_wireless = format!("PID_{PID_G3_V2_WIRELESS:04X}");
    upper.contains(&vid_tag) && (upper.contains(&pid_wired) || upper.contains(&pid_wireless))
}

/// Accumulates mouse movement timestamps over a 5-second window and computes
/// the average polling rate during active movement (ignoring idle pauses).
pub struct PollingRateEstimator {
    last_sample: Option<Instant>,
    active_intervals: u32,
    active_duration: Duration,
}

impl PollingRateEstimator {
    pub fn new() -> Self {
        Self {
            last_sample: None,
            active_intervals: 0,
            active_duration: Duration::ZERO,
        }
    }

    pub fn reset(&mut self) {
        self.last_sample = None;
        self.active_intervals = 0;
        self.active_duration = Duration::ZERO;
    }

    /// Records a mouse movement report timestamp.
    pub fn record_sample(&mut self, now: Instant) {
        if let Some(prev) = self.last_sample {
            let dt = now.saturating_duration_since(prev);
            if dt <= MAX_ACTIVE_GAP {
                self.active_intervals += 1;
                self.active_duration += dt;
            }
        }
        self.last_sample = Some(now);
    }

    /// Finalizes the current window and returns the average polling rate in Hz if
    /// enough active movement samples were collected, then resets for the next window.
    pub fn flush_window(&mut self) -> Option<u32> {
        let hz = if self.active_intervals >= MIN_ACTIVE_INTERVALS
            && self.active_duration >= MIN_ACTIVE_DURATION
        {
            let secs = self.active_duration.as_secs_f64();
            if secs > 0.0 {
                Some((self.active_intervals as f64 / secs).round() as u32)
            } else {
                None
            }
        } else {
            None
        };

        self.reset();
        hz
    }
}

/// Handle for reading the latest measured mouse polling rate (updated every 5 seconds).
pub struct PollingRateMonitor {
    packed_reading: Arc<AtomicU32>,
    generation: Arc<AtomicU64>,
    shutdown_requested: Arc<AtomicBool>,
    hwnd: Arc<AtomicIsize>,
    thread: Option<JoinHandle<()>>,
}

impl PollingRateMonitor {
    pub fn start(ctx: egui::Context) -> Self {
        let packed_reading = Arc::new(AtomicU32::new(0));
        let generation = Arc::new(AtomicU64::new(0));
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let hwnd = Arc::new(AtomicIsize::new(0));

        #[cfg(windows)]
        let thread = win32::spawn_raw_input_thread(
            Arc::clone(&packed_reading),
            Arc::clone(&generation),
            Arc::clone(&shutdown_requested),
            Arc::clone(&hwnd),
            ctx,
        );
        #[cfg(not(windows))]
        let thread = {
            let _ = ctx;
            None
        };

        Self {
            packed_reading,
            generation,
            shutdown_requested,
            hwnd,
            thread,
        }
    }

    #[cfg(test)]
    pub fn disabled() -> Self {
        Self {
            packed_reading: Arc::new(AtomicU32::new(0)),
            generation: Arc::new(AtomicU64::new(0)),
            shutdown_requested: Arc::new(AtomicBool::new(false)),
            hwnd: Arc::new(AtomicIsize::new(0)),
            thread: None,
        }
    }

    /// Clears the displayed reading and discards any partially accumulated window samples.
    pub fn reset(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.packed_reading.store(0, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn set_test_reading(&self, reading: Option<PollingReading>) {
        self.packed_reading
            .store(encode_reading(reading), Ordering::SeqCst);
    }

    /// Returns the last 5-second average polling rate reading, or `None` if unavailable/reset.
    pub fn current_reading(&self) -> Option<PollingReading> {
        decode_reading(self.packed_reading.load(Ordering::Relaxed))
    }
}

impl Drop for PollingRateMonitor {
    fn drop(&mut self) {
        self.shutdown_requested.store(true, Ordering::SeqCst);
        #[cfg(windows)]
        {
            let raw_hwnd = self.hwnd.load(Ordering::SeqCst);
            if raw_hwnd != 0 {
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        raw_hwnd as windows_sys::Win32::Foundation::HWND,
                        windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                        0,
                        0,
                    );
                }
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(windows)]
mod win32 {
    use super::{
        POLL_WINDOW, PollingRateEstimator, PollingReading, decode_reading, encode_reading,
        is_mchose_raw_device_path,
    };
    use eframe::egui;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::mem::size_of;
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
    use std::thread::JoinHandle;
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, GetRawInputDeviceInfoW, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
        RAWINPUTHEADER, RID_INPUT, RIDEV_DEVNOTIFY, RIDEV_INPUTSINK, RIDI_DEVICENAME,
        RIM_TYPEMOUSE, RegisterRawInputDevices,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        HWND_MESSAGE, KillTimer, MSG, PostQuitMessage, RegisterClassW, SetTimer, WM_CLOSE,
        WM_DESTROY, WM_INPUT, WM_INPUT_DEVICE_CHANGE, WM_TIMER, WNDCLASSW,
    };

    const TIMER_ID_FLUSH: usize = 1;

    struct RawInputState {
        estimator: PollingRateEstimator,
        packed_reading: Arc<AtomicU32>,
        generation: Arc<AtomicU64>,
        observed_gen: u64,
        device_cache: HashMap<usize, bool>,
        ctx: egui::Context,
    }

    impl RawInputState {
        fn is_target_mouse(&mut self, hdevice: windows_sys::Win32::Foundation::HANDLE) -> bool {
            if hdevice.is_null() {
                return false;
            }
            let key = hdevice as usize;
            if let Some(&matched) = self.device_cache.get(&key) {
                return matched;
            }

            let matched = query_device_name(hdevice)
                .map(|name| is_mchose_raw_device_path(&name))
                .unwrap_or(false);
            self.device_cache.insert(key, matched);
            matched
        }
    }

    thread_local! {
        static STATE: RefCell<Option<RawInputState>> = const { RefCell::new(None) };
    }

    fn query_device_name(hdevice: windows_sys::Win32::Foundation::HANDLE) -> Option<String> {
        let mut char_count: u32 = 0;
        let res = unsafe {
            GetRawInputDeviceInfoW(hdevice, RIDI_DEVICENAME, ptr::null_mut(), &mut char_count)
        };
        if res == u32::MAX || char_count == 0 {
            return None;
        }
        let mut buf = vec![0u16; char_count as usize];
        let copied = unsafe {
            GetRawInputDeviceInfoW(
                hdevice,
                RIDI_DEVICENAME,
                buf.as_mut_ptr().cast(),
                &mut char_count,
            )
        };
        if copied == u32::MAX {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    pub fn spawn_raw_input_thread(
        packed_reading: Arc<AtomicU32>,
        generation: Arc<AtomicU64>,
        shutdown_requested: Arc<AtomicBool>,
        hwnd_slot: Arc<AtomicIsize>,
        ctx: egui::Context,
    ) -> Option<JoinHandle<()>> {
        std::thread::Builder::new()
            .name("raw-input-polling".to_string())
            .spawn(move || unsafe {
                run_message_loop(
                    packed_reading,
                    generation,
                    shutdown_requested,
                    hwnd_slot,
                    ctx,
                );
            })
            .ok()
    }

    unsafe fn run_message_loop(
        packed_reading: Arc<AtomicU32>,
        generation: Arc<AtomicU64>,
        shutdown_requested: Arc<AtomicBool>,
        hwnd_slot: Arc<AtomicIsize>,
        ctx: egui::Context,
    ) {
        let class_name: Vec<u16> = "MRustHubRawInput\0".encode_utf16().collect();
        let hinstance = unsafe { GetModuleHandleW(ptr::null()) };

        let wc = WNDCLASSW {
            lpfnWndProc: Some(raw_input_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name.as_ptr(),
            ..Default::default()
        };

        // Ignore registration errors if the class was already registered in this process.
        unsafe { RegisterClassW(&wc) };

        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            )
        };
        if hwnd.is_null() {
            return;
        }

        // Publish hwnd before checking shutdown_requested (SeqCst pairs with Drop).
        hwnd_slot.store(hwnd as isize, Ordering::SeqCst);
        if shutdown_requested.load(Ordering::SeqCst) {
            hwnd_slot.store(0, Ordering::SeqCst);
            unsafe { DestroyWindow(hwnd) };
            return;
        }

        let rid = RAWINPUTDEVICE {
            usUsagePage: 0x01, // Generic Desktop Controls
            usUsage: 0x02,     // Mouse
            dwFlags: RIDEV_INPUTSINK | RIDEV_DEVNOTIFY,
            hwndTarget: hwnd,
        };
        if unsafe { RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) } == 0 {
            hwnd_slot.store(0, Ordering::SeqCst);
            unsafe { DestroyWindow(hwnd) };
            return;
        }

        let initial_gen = generation.load(Ordering::SeqCst);
        STATE.with(|cell| {
            *cell.borrow_mut() = Some(RawInputState {
                estimator: PollingRateEstimator::new(),
                packed_reading,
                generation,
                observed_gen: initial_gen,
                device_cache: HashMap::new(),
                ctx,
            });
        });

        let window_ms = POLL_WINDOW.as_millis() as u32;
        unsafe { SetTimer(hwnd, TIMER_ID_FLUSH, window_ms, None) };

        let mut msg = MSG::default();
        while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {
            unsafe { DispatchMessageW(&msg) };
        }

        unsafe { KillTimer(hwnd, TIMER_ID_FLUSH) };
        hwnd_slot.store(0, Ordering::SeqCst);
        STATE.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }

    unsafe extern "system" fn raw_input_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_INPUT => {
                let mut raw = RAWINPUT::default();
                let mut size = size_of::<RAWINPUT>() as u32;
                let copied = unsafe {
                    GetRawInputData(
                        lparam as HRAWINPUT,
                        RID_INPUT,
                        (&mut raw as *mut RAWINPUT).cast(),
                        &mut size,
                        size_of::<RAWINPUTHEADER>() as u32,
                    )
                };
                if copied != u32::MAX && raw.header.dwType == RIM_TYPEMOUSE {
                    let mouse = unsafe { raw.data.mouse };
                    if mouse.lLastX != 0 || mouse.lLastY != 0 {
                        let now = Instant::now();
                        STATE.with(|cell| {
                            if let Some(state) = cell.borrow_mut().as_mut() {
                                let cur_gen = state.generation.load(Ordering::SeqCst);
                                if cur_gen != state.observed_gen {
                                    state.estimator.reset();
                                    state.observed_gen = cur_gen;
                                }
                                if state.is_target_mouse(raw.header.hDevice) {
                                    state.estimator.record_sample(now);
                                }
                            }
                        });
                    }
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_INPUT_DEVICE_CHANGE => {
                let key = lparam as usize;
                STATE.with(|cell| {
                    if let Some(state) = cell.borrow_mut().as_mut() {
                        state.device_cache.remove(&key);
                    }
                });
                0
            }
            WM_TIMER if wparam == TIMER_ID_FLUSH => {
                STATE.with(|cell| {
                    if let Some(state) = cell.borrow_mut().as_mut() {
                        let gen_before = state.generation.load(Ordering::SeqCst);
                        if gen_before != state.observed_gen {
                            state.estimator.reset();
                            state.observed_gen = gen_before;
                            return;
                        }

                        let next_packed = match state.estimator.flush_window() {
                            Some(hz) => encode_reading(Some(PollingReading {
                                hz,
                                is_stale: false,
                            })),
                            None => {
                                let prev = state.packed_reading.load(Ordering::SeqCst);
                                match decode_reading(prev) {
                                    Some(r) => encode_reading(Some(PollingReading {
                                        hz: r.hz,
                                        is_stale: true,
                                    })),
                                    None => 0,
                                }
                            }
                        };

                        let prev = state.packed_reading.swap(next_packed, Ordering::SeqCst);
                        let gen_after = state.generation.load(Ordering::SeqCst);
                        if gen_after != gen_before {
                            let _ = state.packed_reading.compare_exchange(
                                next_packed,
                                0,
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            );
                            state.estimator.reset();
                            state.observed_gen = gen_after;
                        } else if prev != next_packed {
                            state.ctx.request_repaint();
                        }
                    }
                });
                0
            }
            WM_CLOSE => {
                unsafe { DestroyWindow(hwnd) };
                0
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_rate(
        estimator: &mut PollingRateEstimator,
        start: Instant,
        hz: u32,
        count: u32,
    ) -> Instant {
        let step = Duration::from_secs_f64(1.0 / hz as f64);
        let mut t = start;
        for _ in 0..count {
            estimator.record_sample(t);
            t += step;
        }
        t
    }

    #[test]
    fn test_estimator_measures_125hz_and_1000hz_accurately() {
        let mut est = PollingRateEstimator::new();
        let t0 = Instant::now();
        feed_rate(&mut est, t0, 125, 50);
        assert_eq!(est.flush_window(), Some(125));

        let t1 = t0 + Duration::from_secs(5);
        feed_rate(&mut est, t1, 1000, 200);
        assert_eq!(est.flush_window(), Some(1000));
    }

    #[test]
    fn test_estimator_measures_high_rates_4000hz_and_8000hz() {
        let mut est = PollingRateEstimator::new();
        let t0 = Instant::now();
        feed_rate(&mut est, t0, 4000, 400);
        assert_eq!(est.flush_window(), Some(4000));

        let t1 = t0 + Duration::from_secs(5);
        feed_rate(&mut est, t1, 8000, 800);
        assert_eq!(est.flush_window(), Some(8000));
    }

    #[test]
    fn test_estimator_ignores_idle_pauses_between_bursts() {
        let mut est = PollingRateEstimator::new();
        let t0 = Instant::now();
        // Burst 1: 100 samples at 1000 Hz (~100 ms)
        let t_after_b1 = feed_rate(&mut est, t0, 1000, 100);
        // Pause for 3.5 seconds while user is idle
        let t_b2 = t_after_b1 + Duration::from_millis(3500);
        // Burst 2: 100 samples at 1000 Hz
        feed_rate(&mut est, t_b2, 1000, 100);

        let hz = est.flush_window().expect("expected valid reading");
        assert!((990..=1010).contains(&hz), "expected ~1000 Hz, got {hz}");
    }

    #[test]
    fn test_estimator_returns_none_when_idle_or_too_few_samples() {
        let mut est = PollingRateEstimator::new();
        assert_eq!(est.flush_window(), None);

        // Only 5 events (below MIN_ACTIVE_INTERVALS)
        let t0 = Instant::now();
        feed_rate(&mut est, t0, 1000, 5);
        assert_eq!(est.flush_window(), None);
    }

    #[test]
    fn test_estimator_resets_state_after_flush() {
        let mut est = PollingRateEstimator::new();
        let t0 = Instant::now();
        feed_rate(&mut est, t0, 500, 100);
        assert_eq!(est.flush_window(), Some(500));
        // Next window with no movement must yield None rather than stale 500 Hz
        assert_eq!(est.flush_window(), None);
    }

    #[test]
    fn test_is_mchose_raw_device_path() {
        assert!(is_mchose_raw_device_path(
            r"\\?\HID#VID_3837&PID_4245&MI_00#7&1234abcd&0&0000#{378de44c-56ef-11d1-bc8c-00a0c91405dd}"
        ));
        assert!(is_mchose_raw_device_path(
            r"\\?\hid#vid_3837&pid_418c&mi_00#7&abcd#..."
        ));
        // Touchpad / other mouse / virtual device must be rejected
        assert!(!is_mchose_raw_device_path(
            r"\\?\HID#VID_046D&PID_C547&MI_00#7&1234abcd&0&0000#{378de44c-56ef-11d1-bc8c-00a0c91405dd}"
        ));
        assert!(!is_mchose_raw_device_path(r"\\?\HID#SYNAPTICS_TOUCHPAD#..."));
    }

    #[test]
    fn test_reading_encoding_and_reset() {
        assert_eq!(decode_reading(encode_reading(None)), None);

        let fresh = PollingReading {
            hz: 1000,
            is_stale: false,
        };
        assert_eq!(decode_reading(encode_reading(Some(fresh))), Some(fresh));

        let stale = PollingReading {
            hz: 8000,
            is_stale: true,
        };
        assert_eq!(decode_reading(encode_reading(Some(stale))), Some(stale));

        let mon = PollingRateMonitor::disabled();
        assert_eq!(mon.generation.load(Ordering::SeqCst), 0);
        mon.packed_reading
            .store(encode_reading(Some(fresh)), Ordering::SeqCst);
        assert_eq!(mon.current_reading(), Some(fresh));
        mon.reset();
        assert_eq!(mon.current_reading(), None);
        assert_eq!(mon.generation.load(Ordering::SeqCst), 1);
    }
}
