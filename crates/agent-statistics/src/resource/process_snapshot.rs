//! Process snapshot enumeration and per-process resource sampling.

use serde::{Deserialize, Serialize};

/// One running process with sampled resource counters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessSnapshot {
    pub pid: i64,
    pub name: String,
    /// Resident set size in bytes.
    pub rss_bytes: u64,
    /// Cumulative disk bytes read since process start. Absent if unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_read_bytes: Option<u64>,
    /// Cumulative disk bytes written since process start. Absent if unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_write_bytes: Option<u64>,
}

/// Enumerates running processes with sampled resource counters.
pub fn filtered_process_snapshots(keep: impl FnMut(i64, &str) -> bool) -> Vec<ProcessSnapshot> {
    platform_snapshots(keep)
}

/// Sample all processes. Prefer the filtered probe for steady-state reporting.
pub fn live_process_snapshots() -> Vec<ProcessSnapshot> {
    filtered_process_snapshots(|_, _| true)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn platform_snapshots(_: impl FnMut(i64, &str) -> bool) -> Vec<ProcessSnapshot> {
    Vec::new()
}

/// Parses a `ps -axo pid=,rss=,comm=` payload into rss-byte entries.
#[cfg(test)]
fn parse_ps_line(line: &str) -> Option<(i64, u64, &str)> {
    let (pid, rest) = line.trim().split_once(char::is_whitespace)?;
    let (rss, command) = rest.trim_start().split_once(char::is_whitespace)?;
    // comm may be a path containing spaces. Publish only the basename.
    Some((
        pid.parse().ok()?,
        rss.parse::<u64>().ok()?.saturating_mul(1024),
        command.trim_start().rsplit('/').next()?,
    ))
}

/// Parses a `/proc/<pid>/io` payload.
#[cfg(any(test, target_os = "linux"))]
pub fn parse_proc_io(contents: &str) -> (Option<u64>, Option<u64>) {
    let mut read = None;
    let mut write = None;
    for line in contents.lines() {
        let Some(colon) = line.find(':') else {
            continue;
        };
        let key = line[..colon].trim();
        let value = line[colon + 1..].trim();
        let Ok(parsed) = value.parse::<u64>() else {
            continue;
        };
        match key {
            "read_bytes" => read = Some(parsed),
            "write_bytes" => write = Some(parsed),
            _ => {}
        }
    }
    (read, write)
}

/// Parses a `VmRSS:` line from `/proc/<pid>/status`.
#[cfg(any(test, target_os = "linux"))]
pub fn parse_vmrss_kb(contents: &str) -> Option<u64> {
    for line in contents.lines() {
        let Some(colon) = line.find(':') else {
            continue;
        };
        if line[..colon].trim() != "VmRSS" {
            continue;
        }
        let value = line[colon + 1..].trim();
        let kb = value
            .split_whitespace()
            .next()
            .and_then(|text| text.parse::<u64>().ok())?;
        return Some(kb.saturating_mul(1024));
    }
    None
}

/// Normalizes a process name for matching against target process names.
pub fn normalize_process_name(value: &str) -> String {
    let mut basename = value
        .trim()
        .trim_matches('"')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if basename.ends_with(".exe") {
        basename.truncate(basename.len() - 4);
    }
    basename
}

#[cfg(target_os = "macos")]
fn platform_snapshots(mut selected: impl FnMut(i64, &str) -> bool) -> Vec<ProcessSnapshot> {
    // libproc is the operating system's read-only enumeration API. Shelling
    // out to `ps` is neither necessary nor reliable in a sandboxed host: the
    // probe must be able to sample itself without spawning a helper process.
    // SAFETY: a null first sizing query is the documented listallpids form.
    let bytes = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if bytes <= 0 {
        return Vec::new();
    }
    let pid_bytes = size_of::<libc::pid_t>();
    let capacity = (bytes as usize / pid_bytes).saturating_add(256).max(1024);
    let mut pids = vec![0 as libc::pid_t; capacity];
    let buffer_bytes = (capacity * pid_bytes).min(libc::c_int::MAX as usize) as libc::c_int;
    // SAFETY: pids is valid for buffer_bytes bytes and is properly aligned for
    // pid_t; libproc reports the byte count it actually wrote.
    let written = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), buffer_bytes) };
    if written <= 0 {
        return Vec::new();
    }
    let count = (written as usize / pid_bytes).min(capacity);
    let mut snapshots = Vec::new();
    for pid in pids.into_iter().take(count).filter(|pid| *pid > 0) {
        let pid = i64::from(pid);
        let Some(name) = macos_process_name(pid) else {
            continue;
        };
        if !selected(pid, &name) {
            continue;
        }
        let (disk_read, disk_write) = macos_rusage_disk_bytes(pid);
        snapshots.push(ProcessSnapshot {
            pid,
            name,
            rss_bytes: macos_task_info(pid)
                .map(|info| info.pti_resident_size)
                .unwrap_or(0),
            disk_read_bytes: disk_read,
            disk_write_bytes: disk_write,
        });
    }
    snapshots
}

#[cfg(target_os = "macos")]
fn macos_task_info(pid: i64) -> Option<libc::proc_taskinfo> {
    // SAFETY: proc_taskinfo is plain integer data and the output buffer's
    // layout and size correspond to the requested task-info flavor.
    let mut info = unsafe { std::mem::zeroed::<libc::proc_taskinfo>() };
    let size = size_of::<libc::proc_taskinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTASKINFO,
            0,
            (&mut info as *mut libc::proc_taskinfo).cast::<libc::c_void>(),
            size,
        )
    };
    (written == size).then_some(info)
}

#[cfg(target_os = "macos")]
fn macos_process_name(pid: i64) -> Option<String> {
    // SAFETY: proc_bsdinfo is plain data; pbi_comm is a fixed NUL-padded byte
    // array inside the output structure.
    let mut info = unsafe { std::mem::zeroed::<libc::proc_bsdinfo>() };
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast::<libc::c_void>(),
            size,
        )
    };
    if written != size {
        return None;
    }
    let end = info
        .pbi_comm
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(info.pbi_comm.len());
    if end == 0 {
        return None;
    }
    let bytes = info.pbi_comm[..end]
        .iter()
        .map(|byte| *byte as u8)
        .collect::<Vec<_>>();
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
fn sample_ps(
    text: &str,
    mut keep: impl FnMut(i64, &str) -> bool,
    mut disk_bytes: impl FnMut(i64) -> (Option<u64>, Option<u64>),
) -> Vec<ProcessSnapshot> {
    let mut snapshots = Vec::new();
    for (pid, rss_bytes, name) in text.lines().filter_map(parse_ps_line) {
        if !keep(pid, name) {
            continue;
        }
        let (disk_read, disk_write) = disk_bytes(pid);
        snapshots.push(ProcessSnapshot {
            pid,
            name: name.to_owned(),
            rss_bytes,
            disk_read_bytes: disk_read,
            disk_write_bytes: disk_write,
        });
    }
    snapshots
}

#[cfg(target_os = "macos")]
fn macos_rusage_disk_bytes(pid: i64) -> (Option<u64>, Option<u64>) {
    const RUSAGE_INFO_V4: i32 = 4;
    // SAFETY: rusage_info_v4 contains integer counters and a byte array only.
    let mut info = unsafe { std::mem::zeroed::<libc::rusage_info_v4>() };
    let buffer = (&mut info as *mut libc::rusage_info_v4).cast::<libc::rusage_info_t>();
    // SAFETY: the output buffer's layout corresponds to the requested V4 flavor.
    let result = unsafe { libc::proc_pid_rusage(pid as libc::c_int, RUSAGE_INFO_V4, buffer) };
    if result != 0 {
        return (None, None);
    }
    (
        Some(info.ri_diskio_bytesread),
        Some(info.ri_diskio_byteswritten),
    )
}

#[cfg(target_os = "linux")]
fn platform_snapshots(mut selected: impl FnMut(i64, &str) -> bool) -> Vec<ProcessSnapshot> {
    use std::fs;

    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut snapshots = Vec::new();
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i64>() else {
            continue;
        };
        let root = entry.path();
        let name = fs::read_to_string(root.join("comm"))
            .ok()
            .map(|text| text.trim().to_string())
            .unwrap_or_default();
        if name.is_empty() || !selected(pid, &name) {
            continue;
        }
        let rss_bytes = fs::read_to_string(root.join("status"))
            .ok()
            .and_then(|status| parse_vmrss_kb(&status))
            .unwrap_or(0);
        let (disk_read, disk_write) = fs::read_to_string(root.join("io"))
            .ok()
            .map(|io| parse_proc_io(&io))
            .unwrap_or((None, None));
        snapshots.push(ProcessSnapshot {
            pid,
            name,
            rss_bytes,
            disk_read_bytes: disk_read,
            disk_write_bytes: disk_write,
        });
    }
    snapshots
}

#[cfg(windows)]
fn platform_snapshots(mut keep: impl FnMut(i64, &str) -> bool) -> Vec<ProcessSnapshot> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::{
            GetProcessIoCounters, IO_COUNTERS, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    };

    // SAFETY: both APIs return newly owned handles. Check each API's failure
    // sentinel before transferring ownership, including on early return.
    let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if handle == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let list = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut snapshots = Vec::new();
    // SAFETY: list stays open and entry is initialized with its ABI size.
    let mut more = unsafe { Process32FirstW(list.as_raw_handle(), &mut entry) };
    while more != 0 {
        let pid = i64::from(entry.th32ProcessID);
        let len = entry
            .szExeFile
            .iter()
            .position(|&w| w == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
        if keep(pid, &name) {
            let handle =
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.th32ProcessID) };
            let mut process = ProcessSnapshot {
                pid,
                name,
                rss_bytes: 0,
                disk_read_bytes: None,
                disk_write_bytes: None,
            };
            if !handle.is_null() {
                let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
                let mut mem = PROCESS_MEMORY_COUNTERS::default();
                let mut io = IO_COUNTERS::default();
                // SAFETY: both output buffers match the ABI and the process handle
                // stays open until both queries finish. Counters may be unavailable.
                if unsafe {
                    GetProcessMemoryInfo(
                        handle.as_raw_handle(),
                        &mut mem,
                        size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
                    )
                } != 0
                {
                    process.rss_bytes = mem.WorkingSetSize as u64;
                }
                if unsafe { GetProcessIoCounters(handle.as_raw_handle(), &mut io) } != 0 {
                    process.disk_read_bytes = Some(io.ReadTransferCount);
                    process.disk_write_bytes = Some(io.WriteTransferCount);
                }
            }
            snapshots.push(process);
        }
        more = unsafe { Process32NextW(list.as_raw_handle(), &mut entry) };
    }
    snapshots
}

#[cfg(target_os = "macos")]
pub fn host_total_memory_bytes() -> Option<u64> {
    let mut bytes = 0u64;
    let mut len = size_of::<u64>();
    // SAFETY: hw.memsize writes a single uint64_t; no new value is supplied.
    let result = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0 && len == size_of::<u64>() && bytes > 0).then_some(bytes)
}

#[cfg(any(target_os = "linux", test))]
fn parse_mem_total(contents: &str) -> Option<u64> {
    let mut fields = contents
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?
        .split_whitespace();
    let bytes = fields.next()?.parse::<u64>().ok()?.checked_mul(1024)?;
    (fields.next()? == "kB" && bytes > 0).then_some(bytes)
}

#[cfg(target_os = "linux")]
pub fn host_total_memory_bytes() -> Option<u64> {
    parse_mem_total(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

#[cfg(windows)]
pub fn host_total_memory_bytes() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut info = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    (unsafe { GlobalMemoryStatusEx(&mut info) } != 0 && info.ullTotalPhys > 0)
        .then_some(info.ullTotalPhys)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn host_total_memory_bytes() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_rss_lines_parse_kb_into_bytes() {
        assert_eq!(
            parse_ps_line("  123   4567 worker"),
            Some((123, 4567 * 1024, "worker"))
        );
    }

    #[test]
    fn ps_rss_lines_skip_malformed() {
        assert_eq!(parse_ps_line("abc def ghi"), None);
        assert_eq!(parse_ps_line("  1  2"), None);
    }

    #[test]
    fn ps_only_queries_io_for_selected_processes() {
        let ps = (1..=500)
            .map(|pid| format!("{pid}  2 worker\n"))
            .collect::<String>();
        let mut sampled = Vec::new();
        let processes = sample_ps(
            &ps,
            |pid, _| matches!(pid, 15 | 305),
            |pid| {
                sampled.push(pid);
                (Some(7), Some(9))
            },
        );
        assert_eq!(sampled, [15, 305]);
        assert_eq!(processes.len(), 2);
        assert_eq!(processes[1].disk_write_bytes, Some(9));
    }

    #[test]
    fn proc_io_parses_read_and_write_bytes() {
        let (read, write) = parse_proc_io("read_bytes: 5120\nwrite_bytes: 6144\nrchar: 1\n");
        assert_eq!(read, Some(5120));
        assert_eq!(write, Some(6144));
    }

    #[test]
    fn proc_io_missing_counters_are_none() {
        let (read, write) = parse_proc_io("rchar: 1\n");
        assert_eq!(read, None);
        assert_eq!(write, None);
    }

    #[test]
    fn vmrss_parses_kb_into_bytes() {
        assert_eq!(parse_vmrss_kb("VmRSS:\t      512 kB\n"), Some(512 * 1024));
        assert_eq!(parse_vmrss_kb("VmSize: 100 kB\n"), None);
    }

    #[test]
    fn process_names_match_paths_case_and_suffix() {
        assert_eq!(
            normalize_process_name(r#"C:\\Programs\\Cursor.EXE"#),
            "cursor"
        );
        assert_eq!(
            parse_ps_line(" 40  120 /Apps/Editor Beta.app/Contents/MacOS/Editor Beta")
                .unwrap()
                .2,
            "Editor Beta"
        );
    }

    #[test]
    fn linux_mem_total_reads_kib_only() {
        assert_eq!(
            parse_mem_total("MemFree: 1 kB\nMemTotal:  2048 kB\n"),
            Some(2 * 1024 * 1024)
        );
        for value in ["MemFree: 42 kB", "MemTotal: 0 kB", "MemTotal: 2 MB"] {
            assert_eq!(parse_mem_total(value), None);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[test]
    fn selected_current_process_has_resident_memory() {
        let pid = i64::from(std::process::id());
        let mut seen = false;
        let selected = filtered_process_snapshots(|id, _| {
            seen |= id == pid;
            id == pid
        });
        assert!(seen);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].pid, pid);
        assert!(selected[0].rss_bytes > 0);
        assert!(!selected[0].name.is_empty());
        assert!(host_total_memory_bytes().is_some_and(|n| n > 0));
    }
}
