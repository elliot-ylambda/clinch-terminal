//! Stops one process started from a Clinch tab from taking the whole machine down.
//!
//! Every shell Clinch opens descends from Clinch itself (Clinch → terminal server → shell →
//! Claude Code or Codex → whatever they run), so walking Clinch's own process tree finds every
//! command an agent session started, and nothing the user runs anywhere else.
//!
//! On 2026-11-30 a review subagent's stress script grew one Python process to 36.5 GB on a
//! 36 GB Mac in 23 minutes. Processes started from a foreground app sit in a high jetsam band,
//! so macOS killed its own daemons instead, and the machine panicked on a watchdog timeout. The
//! agent had checked the process with `ps`, which reports resident memory: the Python's pages
//! were compressed, so it looked like 2 MB. This guard therefore reads the physical footprint
//! (`ri_phys_footprint`, the number Activity Monitor shows), which counts compressed and
//! swapped memory, and kills any descendant above the limit.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use warpui::{Entity, ModelContext, SingletonEntity};

use crate::settings::ClinchSettings;
use crate::view_components::DismissibleToast;
use crate::workspace::ToastStack;

/// How often the process tree is scanned. A runaway that grows a gigabyte a second overshoots
/// the limit by at most this much before it is stopped.
const SCAN_INTERVAL: Duration = Duration::from_secs(5);

const BYTES_PER_GB: u64 = 1024 * 1024 * 1024;

/// A process the guard stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoppedProcess {
    pub pid: i32,
    pub name: String,
    pub footprint_bytes: u64,
    /// The process's working directory, which names the worktree and so the session.
    pub cwd: Option<String>,
    /// The nearest ancestor that is a Claude Code or Codex session, if any.
    pub agent: Option<String>,
}

/// What makes two stops the same news to the user: the program and the folder it ran in.
type NoticeKey = (String, Option<String>);

#[derive(Default)]
pub struct MemoryGuard {
    /// The stops already shown since Clinch started. An agent often retries a command that was
    /// stopped, so repeats go to the log only.
    noticed: HashSet<NoticeKey>,
}

impl MemoryGuard {
    pub fn new(ctx: &mut ModelContext<Self>) -> Self {
        Self::schedule_scan(ctx);
        Self::default()
    }

    fn schedule_scan(ctx: &mut ModelContext<Self>) {
        let limit_bytes = limit_bytes(*ClinchSettings::as_ref(ctx).memory_guard_limit_gb);
        ctx.spawn(
            async move {
                warpui::r#async::Timer::after(SCAN_INTERVAL).await;
                match limit_bytes {
                    Some(limit) => {
                        platform::stop_descendants_over(std::process::id() as i32, limit)
                    }
                    None => Vec::new(),
                }
            },
            |me, stopped, ctx| {
                me.report(stopped, ctx);
                Self::schedule_scan(ctx);
            },
        );
    }

    fn report(&mut self, stopped: Vec<StoppedProcess>, ctx: &mut ModelContext<Self>) {
        for process in stopped {
            log::warn!("Memory guard: {}", describe(&process));
            if self.already_noticed(&process) {
                continue;
            }
            let Some(window_id) = ctx
                .windows()
                .active_window()
                .or_else(|| ctx.window_ids().next())
            else {
                continue;
            };
            let message = notice(&process);
            self.noticed.insert(notice_key(&process));
            ToastStack::handle(ctx).update(ctx, |toasts, ctx| {
                toasts.add_ephemeral_toast(DismissibleToast::error(message), window_id, ctx);
            });
        }
    }

    fn already_noticed(&self, process: &StoppedProcess) -> bool {
        self.noticed.contains(&notice_key(process))
    }
}

impl Entity for MemoryGuard {
    type Event = ();
}

impl SingletonEntity for MemoryGuard {}

/// The limit in bytes, or `None` when the guard is off (a limit of 0).
pub(crate) fn limit_bytes(limit_gb: u32) -> Option<u64> {
    (limit_gb > 0).then(|| u64::from(limit_gb) * BYTES_PER_GB)
}

fn notice_key(process: &StoppedProcess) -> NoticeKey {
    (process.name.clone(), process.cwd.clone())
}

/// The short notice shown to the user. The log line has the rest.
pub(crate) fn notice(process: &StoppedProcess) -> String {
    let gb = process.footprint_bytes as f64 / BYTES_PER_GB as f64;
    let folder = process
        .cwd
        .as_deref()
        .and_then(|cwd| Path::new(cwd).file_name())
        .map(|folder| format!(" in {}", folder.to_string_lossy()))
        .unwrap_or_default();
    format!(
        "Stopped {}{folder}: it was using {gb:.1} GB of memory",
        process.name
    )
}

/// The full line written to the log for every stop.
pub(crate) fn describe(process: &StoppedProcess) -> String {
    let gb = process.footprint_bytes as f64 / BYTES_PER_GB as f64;
    let mut message = format!(
        "Stopped {} (pid {}) at {gb:.1} GB, over the memory limit",
        process.name, process.pid
    );
    if let Some(agent) = &process.agent {
        message.push_str(&format!(", started by {agent}"));
    }
    if let Some(cwd) = &process.cwd {
        message.push_str(&format!(", in {cwd}"));
    }
    message
}

/// Every process below `root` in a `(pid, parent pid)` table, `root` itself excluded.
pub(crate) fn descendants(root: i32, table: &[(i32, i32)]) -> Vec<i32> {
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for &(pid, ppid) in table {
        if pid != ppid {
            children.entry(ppid).or_default().push(pid);
        }
    }
    let mut seen = HashSet::new();
    let mut stack = vec![root];
    let mut found = Vec::new();
    while let Some(pid) = stack.pop() {
        for &child in children.get(&pid).into_iter().flatten() {
            if seen.insert(child) {
                found.push(child);
                stack.push(child);
            }
        }
    }
    found
}

/// The nearest ancestor of `pid`, below `root`, whose name is an agent CLI.
pub(crate) fn agent_ancestor(
    pid: i32,
    root: i32,
    parents: &HashMap<i32, i32>,
    names: &HashMap<i32, String>,
) -> Option<String> {
    let mut current = parents.get(&pid).copied();
    let mut steps = 0;
    while let Some(ancestor) = current {
        if ancestor == root || steps > 64 {
            return None;
        }
        if let Some(name) = names.get(&ancestor) {
            if is_agent_name(name) {
                return Some(name.clone());
            }
        }
        current = parents.get(&ancestor).copied();
        steps += 1;
    }
    None
}

/// Claude Code installs its binary under its version number (`2.1.330`), so a name that is all
/// digits and dots counts as Claude Code too.
pub(crate) fn is_agent_name(name: &str) -> bool {
    matches!(name, "claude" | "codex" | "devin")
        || (!name.is_empty()
            && name.contains('.')
            && name.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

#[cfg(target_os = "macos")]
mod platform {
    use std::collections::HashMap;
    use std::ffi::CStr;
    use std::mem;

    use super::{agent_ancestor, descendants, StoppedProcess};

    pub fn stop_descendants_over(root: i32, limit: u64) -> Vec<StoppedProcess> {
        let table: Vec<(i32, i32)> = all_pids()
            .into_iter()
            .filter_map(|pid| bsd_info(pid).map(|info| (pid, info.pbi_ppid as i32)))
            .collect();
        let own_exe = std::env::current_exe().ok();
        let mut stopped = Vec::new();
        for pid in descendants(root, &table) {
            let Some(footprint) = footprint(pid) else {
                continue;
            };
            if footprint <= limit {
                continue;
            }
            // Clinch's own terminal server runs the Clinch binary; never stop part of Clinch.
            if own_exe.is_some() && pid_path(pid).as_deref() == own_exe.as_deref() {
                continue;
            }
            let parents: HashMap<i32, i32> = table.iter().copied().collect();
            let names: HashMap<i32, String> = table
                .iter()
                .filter_map(|&(pid, _)| bsd_info(pid).map(|info| (pid, comm(&info))))
                .collect();
            let name = names.get(&pid).cloned().unwrap_or_else(|| pid.to_string());
            let cwd = cwd(pid);
            // SIGKILL: a process this large is usually stalled in the compressor and may not
            // get to run a SIGTERM handler before the machine does.
            // SAFETY: plain signal to a pid we just read from the process table.
            if unsafe { libc::kill(pid, libc::SIGKILL) } == 0 {
                stopped.push(StoppedProcess {
                    pid,
                    name,
                    footprint_bytes: footprint,
                    cwd,
                    agent: agent_ancestor(pid, root, &parents, &names),
                });
            }
        }
        stopped
    }

    fn all_pids() -> Vec<i32> {
        // SAFETY: a null buffer asks for the count; the second call fills a buffer of that size.
        unsafe {
            let count = libc::proc_listallpids(std::ptr::null_mut(), 0);
            if count <= 0 {
                return Vec::new();
            }
            let mut pids = vec![0i32; count as usize + 64];
            let written = libc::proc_listallpids(
                pids.as_mut_ptr().cast(),
                (pids.len() * mem::size_of::<i32>()) as i32,
            );
            pids.truncate(written.max(0) as usize);
            pids.retain(|&pid| pid > 0);
            pids
        }
    }

    fn bsd_info(pid: i32) -> Option<libc::proc_bsdinfo> {
        // SAFETY: zeroed out-struct of the exact size the flavour expects.
        unsafe {
            let mut info: libc::proc_bsdinfo = mem::zeroed();
            let size = mem::size_of::<libc::proc_bsdinfo>() as i32;
            let written = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            );
            (written == size).then_some(info)
        }
    }

    fn comm(info: &libc::proc_bsdinfo) -> String {
        // SAFETY: the kernel NUL-terminates pbi_comm within its fixed length.
        unsafe { CStr::from_ptr(info.pbi_comm.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    }

    fn footprint(pid: i32) -> Option<u64> {
        // SAFETY: zeroed out-struct for the V2 flavour; the kernel fills it for same-user pids.
        unsafe {
            let mut usage: libc::rusage_info_v2 = mem::zeroed();
            let rc = libc::proc_pid_rusage(
                pid,
                libc::RUSAGE_INFO_V2,
                (&mut usage as *mut libc::rusage_info_v2).cast(),
            );
            (rc == 0).then_some(usage.ri_phys_footprint)
        }
    }

    fn pid_path(pid: i32) -> Option<std::path::PathBuf> {
        let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: buffer of the documented maximum size.
        let len =
            unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
        (len > 0).then(|| {
            buffer.truncate(len as usize);
            std::path::PathBuf::from(String::from_utf8_lossy(&buffer).into_owned())
        })
    }

    fn cwd(pid: i32) -> Option<String> {
        // SAFETY: zeroed out-struct of the exact size the flavour expects; vip_path is a
        // NUL-terminated MAXPATHLEN buffer laid out as [[c_char; 32]; 32].
        unsafe {
            let mut info: libc::proc_vnodepathinfo = mem::zeroed();
            let size = mem::size_of::<libc::proc_vnodepathinfo>() as i32;
            let written = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&mut info as *mut libc::proc_vnodepathinfo).cast(),
                size,
            );
            if written != size {
                return None;
            }
            let path = CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast());
            Some(path.to_string_lossy().into_owned()).filter(|p| !p.is_empty())
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::StoppedProcess;

    pub fn stop_descendants_over(_root: i32, _limit: u64) -> Vec<StoppedProcess> {
        Vec::new()
    }
}

#[cfg(test)]
#[path = "memory_guard_tests.rs"]
mod tests;
