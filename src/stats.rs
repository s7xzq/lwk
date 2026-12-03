//! Live memory/CPU readout for the Settings page, counted the way Task Manager
//! does: private memory, and CPU as a share of the whole processor. Only
//! sampled (every 2 s) while the Settings page is open.

use std::time::Instant;

pub struct Usage {
    pub mem_mb: f64,
    pub cpu_pct: f64,
}

#[derive(Default)]
pub struct Sampler {
    last: Option<(Instant, u64, u32, u64)>, // (when, own cpu ns, player pid, player cpu ns)
}

impl Sampler {
    /// Returns (lowkey, player). CPU % needs two samples, so the first call reports 0.
    pub fn sample(&mut self, player_pid: u32) -> (Option<Usage>, Option<Usage>) {
        let now = Instant::now();
        let own = probe(None);
        let player = if player_pid != 0 { probe(Some(player_pid)) } else { None };
        let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
        let pct = |prev_ns: Option<u64>, cur_ns: u64| -> f64 {
            match (self.last, prev_ns) {
                (Some((t, ..)), Some(p)) if cur_ns >= p => {
                    let wall = now.duration_since(t).as_nanos() as f64;
                    if wall > 0.0 {
                        (cur_ns - p) as f64 / wall / cpus * 100.0
                    } else {
                        0.0
                    }
                }
                _ => 0.0,
            }
        };
        let own_usage = own.map(|(mem, cpu)| Usage { mem_mb: mem, cpu_pct: pct(self.last.map(|l| l.1), cpu) });
        let prev_player = self.last.filter(|l| l.2 == player_pid).map(|l| l.3);
        let player_usage = player.map(|(mem, cpu)| Usage { mem_mb: mem, cpu_pct: pct(prev_player, cpu) });
        self.last = Some((now, own.map(|o| o.1).unwrap_or(0), player_pid, player.map(|p| p.1).unwrap_or(0)));
        (own_usage, player_usage)
    }
}

pub fn fmt(u: &Option<Usage>) -> String {
    match u {
        Some(u) => format!("{:.1} MB  ·  {:.1}% CPU", u.mem_mb, u.cpu_pct),
        None => "not running".into(),
    }
}

/// (private memory in MB, total CPU time in ns) for a process (None = ourselves).
fn probe(pid: Option<u32>) -> Option<(f64, u64)> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };
    unsafe {
        let (h, owned) = match pid {
            None => (GetCurrentProcess(), false),
            Some(p) => {
                let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, p);
                if h.is_null() {
                    return None;
                }
                (h, true)
            }
        };
        let mut mc: PROCESS_MEMORY_COUNTERS_EX2 = std::mem::zeroed();
        mc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
        let mem_ok = GetProcessMemoryInfo(h, &mut mc as *mut _ as *mut PROCESS_MEMORY_COUNTERS, mc.cb) != 0;
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (z, z, z, z);
        let times_ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) != 0;
        if owned {
            CloseHandle(h);
        }
        if !mem_ok || !times_ok {
            return None;
        }
        let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) * 100;
        let bytes = if mc.PrivateWorkingSetSize > 0 { mc.PrivateWorkingSetSize } else { mc.PrivateUsage };
        Some((bytes as f64 / 1_048_576.0, ft(k) + ft(u)))
    }
}
