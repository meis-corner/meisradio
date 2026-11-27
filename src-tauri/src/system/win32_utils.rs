use std::process::Child;

#[cfg(windows)]
use std::os::windows::io::AsRawHandle;

#[cfg(windows)]
pub struct ChildJobGuard {
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for ChildJobGuard {}
#[cfg(windows)]
unsafe impl Sync for ChildJobGuard {}

#[cfg(windows)]
impl ChildJobGuard {
    pub fn new() -> Option<Self> {
        use windows::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        unsafe {
            let job = CreateJobObjectW(None, None).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let _ = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            Some(Self { handle: job })
        }
    }

    pub fn assign_std_child(&self, child: &Child) {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::AssignProcessToJobObject;
        unsafe {
            let h = HANDLE(child.as_raw_handle());
            let _ = AssignProcessToJobObject(self.handle, h);
        }
    }

    pub fn assign_tokio_child(&self, child: &tokio::process::Child) {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::AssignProcessToJobObject;
        if let Some(raw) = child.raw_handle() {
            unsafe {
                let h = HANDLE(raw);
                let _ = AssignProcessToJobObject(self.handle, h);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for ChildJobGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(not(windows))]
pub struct ChildJobGuard;
#[cfg(not(windows))]
impl ChildJobGuard {
    pub fn new() -> Option<Self> {
        Some(Self)
    }
    pub fn assign_std_child(&self, _child: &Child) {}
    pub fn assign_tokio_child(&self, _child: &tokio::process::Child) {}
}

#[cfg(windows)]
fn collect_process_tree(my_pid: u32) -> Vec<(u32, String)> {
    use std::collections::HashSet;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };

    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return Vec::new();
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut entries: Vec<(u32, u32, String)> = Vec::new();
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
                entries.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);

        let mut proc_tree = HashSet::new();
        proc_tree.insert(my_pid);
        let mut changed = true;
        while changed {
            changed = false;
            for (pid, ppid, _) in &entries {
                if proc_tree.contains(ppid) && !proc_tree.contains(pid) {
                    proc_tree.insert(*pid);
                    changed = true;
                }
            }
        }

        entries
            .into_iter()
            .filter(|(pid, _, _)| *pid != my_pid && proc_tree.contains(pid))
            .map(|(pid, _, name)| (pid, name))
            .collect()
    }
}

#[cfg(windows)]
pub fn trim_native_memory() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::ProcessStatus::EmptyWorkingSet;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcess, PROCESS_QUERY_INFORMATION,
        PROCESS_SET_QUOTA,
    };

    unsafe {
        let _ = EmptyWorkingSet(GetCurrentProcess());
        let my_pid = GetCurrentProcessId();
        for (pid, _name) in collect_process_tree(my_pid) {
            if let Ok(h) = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_SET_QUOTA, false, pid) {
                let _ = EmptyWorkingSet(h);
                let _ = CloseHandle(h);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn trim_native_memory() {}

#[cfg(windows)]
pub fn set_webview_memory_level(window: &tauri::WebviewWindow, low: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };
    use windows::core::Interface;

    let _ = window.with_webview(move |webview| unsafe {
        if let Ok(core) = webview.controller().CoreWebView2() {
            if let Ok(core19) = core.cast::<ICoreWebView2_19>() {
                let level = if low {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                } else {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                };
                let _ = core19.SetMemoryUsageTargetLevel(level);
            }
        }
    });
}

#[cfg(not(windows))]
pub fn set_webview_memory_level(_window: &tauri::WebviewWindow, _low: bool) {}

#[cfg(all(debug_assertions, windows))]
fn sample_process_metrics(pid: u32) -> Option<(u64, u64, u64)> {
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, GetProcessTimes, OpenProcess,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let ft_to_u64 = |ft: FILETIME| ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);

    unsafe {
        let is_self = pid == GetCurrentProcessId();
        let handle = if is_self {
            GetCurrentProcess()
        } else {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?
        };

        let mut pmc = PROCESS_MEMORY_COUNTERS_EX {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        let mem_ok = GetProcessMemoryInfo(
            handle,
            (&mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            pmc.cb,
        )
        .is_ok();

        let (mut creation, mut exit, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let time_ok =
            GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user).is_ok();

        if !is_self {
            let _ = CloseHandle(handle);
        }

        if !mem_ok {
            return None;
        }
        let cpu_ticks = if time_ok {
            ft_to_u64(kernel).saturating_add(ft_to_u64(user))
        } else {
            0
        };
        Some((pmc.WorkingSetSize as u64, pmc.PrivateUsage as u64, cpu_ticks))
    }
}

#[cfg(all(debug_assertions, windows))]
pub fn start_dev_resource_monitor(state: std::sync::Arc<crate::state::AppState>) {
    use chrono::Local;
    use serde_json::json;
    use std::collections::HashMap;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use windows::Win32::System::Threading::GetCurrentProcessId;

    let log_path = state.paths.data_folder.join("dev-resource.jsonl");
    if let Ok(meta) = std::fs::metadata(&log_path) {
        if meta.len() > 2 * 1024 * 1024 {
            let _ = std::fs::write(&log_path, b"");
        }
    }
    println!(
        "[DevRes] Resource monitor active -> {} (interval: 5s)",
        log_path.display()
    );

    let _ = std::thread::Builder::new()
        .name("dev-resource-monitor".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            let my_pid = unsafe { GetCurrentProcessId() };
            let num_cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1) as f64;
            let start_time = Instant::now();
            let mut last_tick = Instant::now();
            let mut prev_cpu_ticks: HashMap<u32, u64> = HashMap::new();

            loop {
                for _ in 0..10 {
                    if state.is_quitting.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }

                let now = Instant::now();
                let elapsed_secs = now.duration_since(last_tick).as_secs_f64().max(0.1);
                last_tick = now;

                let (rust_ws, rust_priv, rust_ticks) =
                    sample_process_metrics(my_pid).unwrap_or((0, 0, 0));
                let children = collect_process_tree(my_pid);
                let children_count = children.len();

                let mut next_cpu_ticks: HashMap<u32, u64> =
                    HashMap::with_capacity(children_count + 1);
                let mut total_delta_ticks: u64 = 0;

                if let Some(prev) = prev_cpu_ticks.get(&my_pid) {
                    total_delta_ticks =
                        total_delta_ticks.saturating_add(rust_ticks.saturating_sub(*prev));
                }
                next_cpu_ticks.insert(my_pid, rust_ticks);

                let mut child_ws: u64 = 0;
                let mut child_priv: u64 = 0;
                for (pid, _name) in children {
                    if let Some((ws, priv_b, ticks)) = sample_process_metrics(pid) {
                        child_ws = child_ws.saturating_add(ws);
                        child_priv = child_priv.saturating_add(priv_b);
                        if let Some(prev) = prev_cpu_ticks.get(&pid) {
                            total_delta_ticks =
                                total_delta_ticks.saturating_add(ticks.saturating_sub(*prev));
                        }
                        next_cpu_ticks.insert(pid, ticks);
                    }
                }
                prev_cpu_ticks = next_cpu_ticks;

                let cpu_pct = (total_delta_ticks as f64
                    / (elapsed_secs * 10_000_000.0 * num_cpus))
                    * 100.0;

                let to_mb = |b: u64| ((b as f64 / (1024.0 * 1024.0)) * 10.0).round() / 10.0;
                let rust_ws_mb = to_mb(rust_ws);
                let rust_priv_mb = to_mb(rust_priv);
                let child_ws_mb = to_mb(child_ws);
                let child_priv_mb = to_mb(child_priv);
                let total_ws_mb = to_mb(rust_ws.saturating_add(child_ws));
                let total_priv_mb = to_mb(rust_priv.saturating_add(child_priv));
                let cpu_round = (cpu_pct * 10.0).round() / 10.0;

                let time_str = Local::now().format("%H:%M:%S").to_string();
                println!(
                    "[DevRes {time_str}] Rust: {rust_ws_mb:.1} MB (priv {rust_priv_mb:.1} MB) | Children ({children_count}): {child_ws_mb:.1} MB | Total: {total_ws_mb:.1} MB | CPU: {cpu_round:.1}%"
                );

                if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&log_path) {
                    let row = json!({
                        "ts": Local::now().to_rfc3339(),
                        "uptimeSec": start_time.elapsed().as_secs(),
                        "rustWsMb": rust_ws_mb,
                        "rustPrivMb": rust_priv_mb,
                        "childrenCount": children_count,
                        "childrenWsMb": child_ws_mb,
                        "childrenPrivMb": child_priv_mb,
                        "totalWsMb": total_ws_mb,
                        "totalPrivMb": total_priv_mb,
                        "cpuPct": cpu_round,
                    });
                    let _ = writeln!(file, "{row}");
                }
            }
        });
}

#[cfg(not(all(debug_assertions, windows)))]
pub fn start_dev_resource_monitor(state: std::sync::Arc<crate::state::AppState>) {
    let _ = state;
}

#[cfg(all(test, debug_assertions, windows))]
mod tests {
    use super::*;

    #[test]
    fn test_dev_resource_monitor_sample_self() {
        let pid = unsafe { windows::Win32::System::Threading::GetCurrentProcessId() };
        let (ws, _priv_b, _ticks) =
            sample_process_metrics(pid).expect("sample_process_metrics should succeed for self");
        assert!(ws > 0);
    }
}
