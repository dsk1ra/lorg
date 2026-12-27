use nvml_wrapper::{enum_wrappers::device::TemperatureSensor, enums::device::UsedGpuMemory, Nvml};
use procfs::process::{all_processes, FDTarget, MMapPath, Process};
use procfs::{Current, CurrentSI, KernelStats, Meminfo};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct Proc {
    pub pid: i32,
    pub start: u64, // clock ticks after boot: with the pid, tells a process from a later one given the same pid
    pub ppid: i32,
    pub uid: u32,
    pub name: String,
    pub state: char,
    pub cpu: f32, // % of the whole machine
    pub rss: u64,
    pub io_r: f64, // bytes/s
    pub io_w: f64,
    pub gpu: f32,
    pub vram: u64,
    pub kthread: bool, // a thread of the kernel, not a program
    pub hidden: bool,  // another user's: its disk I/O and open files are not ours to see
    pub label: String, // the full program name; `name` is the kernel's, cut at 15 bytes
    pub args: String,  // command line after the program, control characters blanked
}

#[derive(Clone)]
pub struct Gpu {
    pub kind: &'static str, // "igpu" or "dgpu"
    pub name: String,
    // "asleep" (powered off), "idle" (awake, nothing on it), "in use" (a process has work on it), or what is wrong
    pub state: &'static str,
    pub busy: Option<f32>,
    pub vram: Option<(u64, u64)>,
    pub temp: Option<f32>,
    pub watts: Option<f64>, // a discrete card's own meter; `Sys::gpu_watts` has the integrated ones too
}

#[derive(Clone)]
pub struct Sensor {
    pub chip: String,
    pub label: String,
    pub value: f64,
    pub fan: bool,
    pub crit: Option<f64>, // limit from hwmon: °C (crit, else max), or a fan's top rpm
}

#[derive(Clone, Default)]
pub struct Sys {
    pub cpu: f32,
    pub cores: Vec<f32>,
    pub core_ids: Vec<usize>, // their numbers: with some switched off, not just 0, 1, 2
    pub ghz: Option<f64>, // mean of the cores' current clocks
    pub load: [f32; 3],
    pub cached: u64,
    pub shared: u64, // tmpfs and graphics buffers: counted as cache but never reclaimable
    pub uptime: f64,
    pub mem: (u64, u64),
    pub swap: (u64, u64),
    pub net: (f64, f64),
    pub net_total: (f64, f64), // bytes since each interface came up: since boot for built-in ones
    pub disks: Vec<(String, f64, f64)>,
    pub gpus: Vec<Gpu>,
    pub sensors: Vec<Sensor>,
    pub power: Power,
}

/// Where the power goes: read with the sensors, on their thread, as the battery answers over ACPI.
#[derive(Clone, Default)]
pub struct Power {
    pub profile: Option<String>, // platform profile: quiet, balanced, performance
    pub ac: Option<bool>,
    pub bat: Option<Battery>,
    pub apu: Option<f64>, // watts the cpu and its graphics draw together (amdgpu PPT)
    pub igpu: Option<f64>, // the graphics' share of those
    pub cpu: Option<f64>, // the rest of them, or what RAPL counts for the cpu packages
}

#[derive(Clone, Default)]
pub struct Battery {
    pub pct: f64,
    pub status: String, // charging, discharging, full, not charging
    pub watts: f64,
    pub now: f64, // Wh
    pub full: f64,
    pub design: f64,
    pub limit: f64, // % the charger stops at
}

/// One battery from its files. Some count charge (µAh) instead of energy (µWh); times the voltage it is the same.
fn battery(get: impl Fn(&str) -> Option<String>) -> Battery {
    let num = |f: &str| get(f)?.parse::<f64>().ok();
    // in whole units; some drivers give a negative power or current while discharging
    let n = |f: &str| num(f).map(|v| v.abs() / 1e6);
    let volts = n("voltage_min_design").filter(|&v| v > 0.0).or_else(|| n("voltage_now")).unwrap_or(0.0);
    let wh = |f: &str| n(&format!("energy_{f}")).or_else(|| Some(n(&format!("charge_{f}"))? * volts)).unwrap_or(0.0);
    Battery {
        pct: num("capacity").unwrap_or(0.0),
        status: get("status").unwrap_or_default().to_lowercase(),
        watts: n("power_now").or_else(|| Some(n("current_now")? * n("voltage_now")?)).unwrap_or(0.0),
        now: wh("now"),
        full: wh("full"),
        design: wh("full_design"),
        limit: num("charge_control_end_threshold").unwrap_or(100.0),
    }
}

/// Two batteries as one: some ThinkPads have a second, and drain or fill them in turn.
fn both(a: Battery, b: Battery) -> Battery {
    let (now, full) = (a.now + b.now, a.full + b.full);
    let busy = ["discharging", "charging"].into_iter().find(|s| a.status == *s || b.status == *s).map(String::from);
    Battery {
        pct: if full > 0.0 { now / full * 100.0 } else { (a.pct + b.pct) / 2.0 },
        status: busy.unwrap_or(a.status),
        watts: a.watts + b.watts,
        now,
        full,
        design: a.design + b.design,
        limit: a.limit.max(b.limit),
    }
}

/// Whether this amdgpu hwmon folder belongs to graphics inside a cpu: only those have a northbridge voltage.
fn integrated(hwmon: &Path) -> bool {
    read(hwmon.join("in1_label")).as_deref() == Some("vddnb")
}

/// Watts of the graphics inside an AMD chip, from the driver's table gpu_metrics in version 2.1 (laptop Ryzen 6000
/// to 8000). What it calls gfx power is the supply that the graphics share with the cores, so the cores'
/// own watts come off. The cores' cache stays in: on a 6800H that is 1 W idle, 3 W with only the cores busy.
// ponytail: other versions give None, and the cpu then counts the graphics in; 2.2 to 2.4 (Steam Deck) and
// 3.0 (Ryzen AI 300) have the graphics' own watts, once there is such a machine to check them on
fn igpu_watts(m: &[u8]) -> Option<f64> {
    if m.get(2..4)? != [2, 1] {
        return None;
    }
    let mw = |i: usize| m.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]])).filter(|&v| v != u16::MAX).map(f64::from);
    mw(48)?; // some chips leave the cores out, and the shared supply alone says nothing about the graphics
    let cores: f64 = (48..64).step_by(2).filter_map(mw).sum();
    Some((mw(46)? - cores).max(0.0) / 1000.0)
}

/// Joules that all cpu packages have used, by a counter that wraps. Only root may read it.
fn rapl() -> Option<f64> {
    let zones = fs::read_dir("/sys/class/powercap").ok()?.flatten().map(|e| e.path());
    // "intel-rapl:0" on AMD too; "intel-rapl:0:0" is a part of it and "intel-rapl-mmio:0" the same again
    let zones = zones.filter(|z| z.file_name().and_then(|n| n.to_str()?.strip_prefix("intel-rapl:")).is_some_and(|n| !n.contains(':')));
    let packages = zones.filter(|z| read(z.join("name")).is_some_and(|n| n.starts_with("package")));
    packages.filter_map(|z| read_num(z.join("energy_uj"))).map(|v| v as f64 / 1e6).reduce(|a, b| a + b)
}

/// `last`: when RAPL was read before and what it said, as watts are the difference between two looks.
pub fn power(last: &mut Option<(Instant, f64)>) -> Power {
    let mut p = Power { profile: read("/sys/firmware/acpi/platform_profile"), ..Default::default() };
    let mut supplies: Vec<PathBuf> = fs::read_dir("/sys/class/power_supply").into_iter().flatten().flatten().map(|e| e.path()).collect();
    supplies.sort();
    // a wireless mouse has a battery too, and says that it powers only itself
    supplies.retain(|d| read(d.join("scope")).as_deref() != Some("Device"));
    for d in supplies {
        match read(d.join("type")).as_deref() {
            // charging over USB-C leaves the barrel plug offline, so any one of them will do
            Some("Mains" | "USB") => p.ac = read_num(d.join("online")).map(|v| v > 0 || p.ac == Some(true)).or(p.ac),
            Some("Battery") if read_num(d.join("present")) != Some(0) => {
                let b = battery(|f| read(d.join(f)));
                p.bat = Some(match p.bat.take() {
                    Some(a) => both(a, b),
                    None => b,
                });
            }
            _ => {}
        }
    }
    if p.bat.is_none() && p.ac == Some(false) {
        p.ac = None; // a desktop's empty USB-C port does not mean that it runs on a battery
    }
    // an APU's amdgpu reports the whole package
    for h in fs::read_dir("/sys/class/hwmon").into_iter().flatten().flatten().map(|e| e.path()) {
        if read(h.join("name")).as_deref() == Some("amdgpu") && integrated(&h) && read(h.join("power1_label")).as_deref() == Some("PPT") {
            p.apu = read_num(h.join("power1_input")).map(|v| v as f64 / 1e6);
            p.igpu = fs::read(h.join("device/gpu_metrics")).ok().and_then(|m| igpu_watts(&m));
            break;
        }
    }
    p.cpu = p.apu.map(|a| (a - p.igpu.unwrap_or(0.0)).max(0.0)).or_else(|| {
        let now = (Instant::now(), rapl()?);
        let (at, joules) = last.replace(now)?;
        // less than before: the counter wrapped, so wait for the next look
        Some((now.1 - joules) / (now.0 - at).as_secs_f64()).filter(|w| *w >= 0.0 && w.is_finite())
    });
    p
}

impl Sys {
    pub fn cpu_temp(&self) -> Option<f64> {
        let cpu = ["k10temp", "coretemp", "zenpower"];
        self.sensors.iter().find(|s| cpu.contains(&s.chip.as_str())).map(|s| s.value)
    }
    pub fn gpu_watts(&self, g: &Gpu) -> Option<f64> {
        g.watts.or(self.power.igpu.filter(|_| g.kind == "igpu"))
    }
    pub fn gpu_busy(&self) -> Option<f32> {
        self.gpus.iter().filter_map(|g| g.busy).reduce(f32::max)
    }
    /// Load of the busiest card of this kind ("igpu" or "dgpu"), while one reports it.
    pub fn busy(&self, kind: &str) -> Option<f32> {
        self.gpus.iter().filter(|g| g.kind == kind).filter_map(|g| g.busy).reduce(f32::max)
    }
    pub fn gpu_temp(&self) -> Option<f32> {
        self.gpus.iter().filter_map(|g| g.temp).reduce(f32::max)
    }
}

#[derive(Clone, Copy)]
struct Prev {
    start: u64,
    ticks: u64,
    rd: u64,
    wr: u64,
}

/// What is remembered about one NVIDIA card between looks.
struct Nv {
    minor: Option<u32>,           // the 1 of /dev/nvidia1, looked up only where there are several cards
    seen: u64,                    // time of the newest per-process sample
    util: HashMap<i32, (f32, u64)>, // newest sm% and its timestamp per process, held between NVML's samples
    vram: Option<(u64, u64)>,     // used and total from the last NVML look; the total is kept on disk too
    empty: Option<(Instant, u32)>, // when NVML last listed nobody (or failed) on an awake card no visible process holds, and how many times running
    blind: bool,                  // NVML is missing or does not match the driver, so the load is unknown
}

pub struct Sampler {
    prev: HashMap<i32, Prev>,
    cpu: (u64, u64),
    cores: (Vec<usize>, Vec<(u64, u64)>), // their numbers, then busy and total ticks
    pub model: String,
    radeon: Option<String>, // the graphics the cpu names as its own: "Radeon 780M"
    net: (u64, u64),
    disks: HashMap<String, (u64, u64)>,
    at: Option<Instant>,
    ncpu: f64,
    tps: f64,
    page: u64,
    me: i32,
    root: bool, // root reads every process's open files, so no holder of the card is hidden from it
    nv: HashMap<PathBuf, Nv>,
    drm: HashMap<(String, String), (u64, u64)>, // busy and total of each engine, by the card's client and the engine's name
    names: HashMap<PathBuf, String>,
    sensors: Arc<Mutex<(Vec<Sensor>, Power)>>, // the latest read from the sensor thread
    want: (mpsc::Sender<bool>, bool),  // asks that thread for every sensor, or just the cheap ones
}

impl Sampler {
    pub fn new() -> Self {
        // nvml-wrapper loads libnvidia-ml on every Nvml::init and unloads it on drop, and NVIDIA's library
        // leaves an eventfd open at each unload: at a 100 ms refresh that ran lorg out of files (1024) in
        // about a minute, and every panel went blank. One reference held for the life of the process keeps
        // the library loaded, so those loads only count references. Shutting NVML down still closes
        // /dev/nvidia*, so the card can sleep.
        // SAFETY: dlopen with a constant, NUL-terminated name; the handle is deliberately never closed.
        let _ = unsafe { libc::dlopen(c"libnvidia-ml.so.1".as_ptr(), libc::RTLD_LAZY) };
        // sensors are read on their own thread, once a second: an NVMe temperature is a command to
        // the drive and takes 10-60 ms, which on this thread froze the screen every second
        let sensors = Arc::new(Mutex::new(Default::default()));
        let (tx, rx) = mpsc::channel::<bool>();
        let shared = Arc::clone(&sensors);
        std::thread::spawn(move || {
            let mut all = false;
            let mut rapl = None;
            loop {
                if !all {
                    rapl = None; // or the first watts back on the hardware tab would be the mean since it was left
                }
                let s = (self::sensors(all), if all { power(&mut rapl) } else { Power::default() });
                // a request for the other set that came in meanwhile makes this read stale
                match rx.try_recv() {
                    Ok(a) => {
                        all = a;
                        continue;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => return,
                    Err(mpsc::TryRecvError::Empty) => {}
                }
                if let Ok(mut g) = shared.lock() {
                    *g = s;
                }
                match rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(a) => all = a,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        });
        let info = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        let (model, radeon) = cpu_name(info.lines().find(|l| l.starts_with("model name")).and_then(|l| l.split_once(':')).map_or("", |(_, m)| m.trim()));
        Sampler {
            prev: HashMap::new(),
            cpu: (0, 0),
            cores: Default::default(),
            model,
            radeon,
            net: (0, 0),
            disks: HashMap::new(),
            at: None,
            ncpu: KernelStats::current().map_or(1.0, |k| k.cpu_time.len().max(1) as f64),
            tps: procfs::ticks_per_second() as f64,
            page: procfs::page_size(),
            me: std::process::id() as i32,
            // SAFETY: geteuid has no preconditions.
            root: unsafe { libc::geteuid() } == 0,
            nv: HashMap::new(),
            drm: HashMap::new(),
            names: HashMap::new(),
            sensors,
            want: (tx, false),
        }
    }

    /// Every sensor, read now: for the first frame of the hardware tab. The thread keeps it fresh after.
    pub fn all_sensors_now(&mut self) -> (Vec<Sensor>, Power) {
        let s = (sensors(true), power(&mut None));
        if let Ok(mut g) = self.sensors.lock() {
            *g = s.clone();
        }
        self.want.1 = true;
        let _ = self.want.0.send(true);
        s
    }

    /// `all_sensors`: also read sensors that poke hardware (NVMe, Wi-Fi, DIMM), only wanted on screen.
    pub fn sample(&mut self, all_sensors: bool) -> (Sys, Vec<Proc>) {
        let now = Instant::now();
        let dt = self.at.map_or(0.0, |t| now.duration_since(t).as_secs_f64());
        self.at = Some(now);
        let rate = |cur: u64, old: Option<u64>| match old {
            Some(o) if dt > 0.0 => cur.saturating_sub(o) as f64 / dt,
            _ => 0.0,
        };

        let mut procs = Vec::new();
        let mut next = HashMap::new();
        let mut nv_users = HashSet::new(); // which /dev/nvidia* some process holds, by number
        let mut drm_load: HashMap<String, HashMap<String, f64>> = HashMap::new(); // by PCI address, for the cards that some process is a client of
        let mut drm = HashMap::new();
        for p in all_processes().into_iter().flatten().flatten() {
            let Ok(st) = p.stat() else { continue };
            let ticks = st.utime + st.stime;
            let io = p.io();
            let hidden = io.is_err();
            let (rd, wr) = io.map_or((0, 0), |i| (i.read_bytes, i.write_bytes));
            let (clients, nv) = drm_usage(st.pid);
            if st.pid != self.me {
                nv_users.extend(nv);
            }
            let (mut gpu, mut vram) = (0.0, 0);
            for c in clients {
                vram += c.vram;
                let load = drm_load.entry(c.card).or_default();
                for (engine, busy, of) in c.engines {
                    let key = (c.id.clone(), engine.clone());
                    let frac = self.drm.get(&key).map_or(0.0, |&(b, o)| {
                        let of = if of > 0 { of.saturating_sub(o) as f64 } else { dt * 1e9 };
                        if of > 0.0 { busy.saturating_sub(b) as f64 / of } else { 0.0 }
                    });
                    gpu += frac;
                    // a client handed to a second process is listed under both, and counts once for the card
                    if drm.insert(key, (busy, of)).is_none() {
                        *load.entry(engine).or_default() += frac;
                    }
                }
            }
            let old = self.prev.get(&st.pid).filter(|o| o.start == st.starttime).copied();
            let argv = p.cmdline().unwrap_or_default();
            let clean = |s: &str| s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>();
            let base = argv.first().map(|a| a.rsplit('/').next().unwrap_or(a).to_string()).unwrap_or_default();
            let label = if st.comm.len() >= 15 && base.starts_with(&st.comm) { clean(&base) } else { st.comm.clone() };
            let args = clean(&argv.iter().skip(1).map(String::as_str).collect::<Vec<_>>().join(" "));
            procs.push(Proc {
                pid: st.pid,
                start: st.starttime,
                ppid: st.ppid,
                uid: p.uid().unwrap_or(0),
                state: st.state,
                cpu: (rate(ticks, old.map(|o| o.ticks)) / self.tps / self.ncpu * 100.0) as f32,
                rss: st.rss * self.page,
                io_r: rate(rd, old.map(|o| o.rd)),
                io_w: rate(wr, old.map(|o| o.wr)),
                gpu: (gpu * 100.0).min(100.0) as f32,
                vram,
                kthread: st.flags & 0x0020_0000 != 0, // PF_KTHREAD
                hidden,
                name: st.comm,
                label,
                args,
            });
            next.insert(st.pid, Prev { start: st.starttime, ticks, rd, wr });
        }
        self.prev = next;
        self.drm = drm;

        let mut sys = Sys::default();
        if let Ok(k) = KernelStats::current() {
            let t = &k.total;
            let busy = t.user + t.nice + t.system + t.irq.unwrap_or(0) + t.softirq.unwrap_or(0) + t.steal.unwrap_or(0);
            let total = busy + t.idle + t.iowait.unwrap_or(0);
            if self.cpu.1 > 0 && total > self.cpu.1 {
                sys.cpu = busy.saturating_sub(self.cpu.0) as f32 / (total - self.cpu.1) as f32 * 100.0;
            }
            self.cpu = (busy, total);
            self.ncpu = k.cpu_time.len().max(1) as f64;
            // /proc/stat leaves out the cores that are switched off
            sys.core_ids = Some(cpu_list(&read("/sys/devices/system/cpu/online").unwrap_or_default())).filter(|l| l.len() == k.cpu_time.len()).unwrap_or_else(|| (0..k.cpu_time.len()).collect());
            if self.cores.0 != sys.core_ids {
                self.cores = (sys.core_ids.clone(), Vec::new());
            }
            let mut next = Vec::new();
            for (i, t) in k.cpu_time.iter().enumerate() {
                let busy = t.user + t.nice + t.system + t.irq.unwrap_or(0) + t.softirq.unwrap_or(0) + t.steal.unwrap_or(0);
                let total = busy + t.idle + t.iowait.unwrap_or(0);
                let pct = match self.cores.1.get(i) {
                    Some(&(b, tt)) if total > tt => busy.saturating_sub(b) as f32 / (total - tt) as f32 * 100.0,
                    _ => 0.0,
                };
                sys.cores.push(pct);
                next.push((busy, total));
            }
            self.cores.1 = next;
        }
        let khz: Vec<f64> = sys
            .core_ids
            .iter()
            .filter_map(|i| fs::read_to_string(format!("/sys/devices/system/cpu/cpu{i}/cpufreq/scaling_cur_freq")).ok()?.trim().parse().ok())
            .collect();
        sys.ghz = (!khz.is_empty()).then(|| khz.iter().sum::<f64>() / khz.len() as f64 / 1e6);
        if let Ok(l) = procfs::LoadAverage::current() {
            sys.load = [l.one, l.five, l.fifteen];
        }
        sys.uptime = procfs::Uptime::current().map_or(0.0, |u| u.uptime);
        if let Ok(m) = Meminfo::current() {
            // a container can report more available than its total
            sys.mem = (m.mem_total.saturating_sub(m.mem_available.unwrap_or(m.mem_free)), m.mem_total);
            sys.swap = (m.swap_total.saturating_sub(m.swap_free), m.swap_total);
            sys.cached = m.cached + m.buffers;
            sys.shared = m.shmem.unwrap_or(0);
        }
        if let Ok(devs) = procfs::net::dev_status() {
            let (rx, tx) = devs
                .values()
                // physical interfaces only: tunnels such as tailscale0 carry traffic that crosses the
                // wire again, wrapped, on wlo1 or eth, and loopback never leaves the machine
                .filter(|d| Path::new(&format!("/sys/class/net/{}/device", d.name)).exists())
                .fold((0, 0), |a, d| (a.0 + d.recv_bytes, a.1 + d.sent_bytes));
            sys.net = (rate(rx, Some(self.net.0)), rate(tx, Some(self.net.1)));
            self.net = (rx, tx);
            sys.net_total = (rx as f64, tx as f64);
        }
        if let Ok(ds) = procfs::diskstats() {
            let mut next = HashMap::new();
            // /sys/block/X/device exists for real disks only: no loop, zram or partitions
            for d in ds.into_iter().filter(|d| Path::new(&format!("/sys/block/{}/device", d.name)).exists()) {
                let (r, w) = (d.sectors_read * 512, d.sectors_written * 512);
                let old = self.disks.get(&d.name).copied();
                sys.disks.push((d.name.clone(), rate(r, old.map(|o| o.0)), rate(w, old.map(|o| o.1))));
                next.insert(d.name, (r, w));
            }
            self.disks = next;
        }
        sys.gpus = self.gpus(&nv_users, &drm_load, &mut procs);
        if self.want.1 != all_sensors {
            self.want.1 = all_sensors;
            let _ = self.want.0.send(all_sensors);
        }
        (sys.sensors, sys.power) = self.sensors.lock().map(|s| s.clone()).unwrap_or_default();
        (sys, procs)
    }

    fn gpus(&mut self, nv_users: &HashSet<u32>, drm_load: &HashMap<String, HashMap<String, f64>>, procs: &mut [Proc]) -> Vec<Gpu> {
        let mut out = Vec::new();
        let Ok(dir) = fs::read_dir("/sys/class/drm") else { return out };
        let mut cards: Vec<PathBuf> = dir
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("card") && !n.to_string_lossy().contains('-')))
            .collect();
        cards.sort();
        let mut seen = HashSet::new();
        for card in cards {
            let Ok(dev) = fs::canonicalize(card.join("device")) else { continue };
            if !seen.insert(dev.clone()) {
                continue;
            }
            let driver = fs::read_link(dev.join("driver")).ok().and_then(|d| Some(d.file_name()?.to_string_lossy().into_owned()));
            let slot = self.names.entry(dev.clone()).or_insert_with(|| pci_name(&dev)).clone();
            let addr = dev.file_name().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
            let vendor = read(dev.join("vendor")).unwrap_or_default();
            let (amd, intel) = (driver.as_deref() == Some("amdgpu"), vendor == "0x8086");
            match driver.as_deref() {
                Some("nvidia") => {
                    let mut nv = self.nv.remove(&dev).unwrap_or_else(|| Nv::new(&addr));
                    let held = nv.minor.map_or(!nv_users.is_empty(), |m| nv_users.contains(&m));
                    out.push(nv.look(&addr, status(&dev), slot, held, self.root, procs));
                    self.nv.insert(dev, nv);
                }
                // amdgpu, i915, xe, nouveau, radeon. Another vendor's is a virtual machine's display or a
                // server's management chip
                Some(_) if amd || ["0x8086", "0x10de", "0x1002"].contains(&vendor.as_str()) => {
                    let hwmon = fs::read_dir(dev.join("hwmon")).ok().and_then(|mut d| Some(d.next()?.ok()?.path()));
                    // Intel's integrated graphics always sit at this address; an Arc card does not
                    let kind = if if amd { hwmon.as_deref().is_none_or(integrated) } else { intel && addr == "0000:00:02.0" } { "igpu" } else { "dgpu" };
                    // the pci list has one entry for "740M / 760M / 780M"; the cpu knows which of them it has
                    let name = self.radeon.clone().filter(|r| kind == "igpu" && r.rsplit(' ').next().is_some_and(|n| slot.contains(n))).unwrap_or(slot);
                    let load = drm_load.get(&addr);
                    let state = if status(&dev).as_deref() == Some("suspended") { "asleep" } else if load.is_some() { "in use" } else { "idle" };
                    let mut g = Gpu { kind, name, state, busy: None, vram: None, temp: None, watts: None };
                    // these reads wake a sleeping card, and would keep one that nobody uses from falling asleep
                    if state == "in use" || kind == "igpu" && state == "idle" {
                        // ponytail: Intel gives no load for the card, so it is the busiest engine of the
                        // processes that we can see; the perf counters have it all, for root
                        let engines = load.filter(|l| intel && !l.is_empty()).map(|l| l.values().fold(0.0, |a: f64, &b| a.max(b)));
                        g.busy = read_num(dev.join("gpu_busy_percent")).map(|v| v as f32).or(engines.map(|v| (v * 100.0).min(100.0) as f32));
                        g.vram = read_num(dev.join("mem_info_vram_used")).zip(read_num(dev.join("mem_info_vram_total")));
                        // integrated, power1 is the whole chip: see `power`
                        let own = hwmon.as_ref().filter(|_| kind == "dgpu");
                        g.watts = own.and_then(|h| ["power1_average", "power1_input"].iter().find_map(|p| read_num(h.join(p)))).map(|w| w as f64 / 1e6);
                        // xe has no temp1: its package is temp2
                        g.temp = hwmon.and_then(|h| ["temp1_input", "temp2_input"].iter().find_map(|t| read_num(h.join(t)))).map(|t| t as f32 / 1000.0);
                    }
                    out.push(g);
                }
                _ => {}
            }
        }
        out
    }
}

/// A card's power state. Only sysfs: anything touching the card (NVML, PCI config, lspci) wakes it.
fn status(dev: &Path) -> Option<String> {
    read(dev.join("power/runtime_status"))
}

impl Nv {
    fn new(addr: &str) -> Self {
        let cards = Path::new("/proc/driver/nvidia/gpus");
        let minor = if fs::read_dir(cards).is_ok_and(|d| d.count() > 1) {
            let info = fs::read_to_string(cards.join(addr).join("information")).unwrap_or_default();
            info.lines().find_map(|l| l.strip_prefix("Device Minor:")?.trim().parse().ok())
        } else {
            None
        };
        Nv { minor, seen: 0, util: HashMap::new(), vram: vram_file(addr).and_then(read_num).map(|t| (0, t)), empty: None, blind: false }
    }

    /// `held`: a process that we can see has the card open. `root` sees all of them.
    fn look(&mut self, addr: &str, status: Option<String>, name: String, held: bool, root: bool, procs: &mut [Proc]) -> Gpu {
        // asleep, its memory is powered off ("Video Memory: Off" in /proc/driver/nvidia), so 0 of the
        // total last seen. The size is only known from NVML, which would wake the card: until the first
        // wake ever it is 0, shown as unknown
        let mut g = Gpu { kind: "dgpu", name, state: "asleep", busy: None, vram: Some((0, self.vram.map_or(0, |(_, t)| t))), temp: None, watts: None };
        if status.as_deref() == Some("suspended") {
            self.empty = None; // the next wake is news: ask then
            return g;
        }
        g.vram = self.vram.or(g.vram);
        // Poll NVML freely only while a process we can see holds the card: our own polling would keep an
        // idle card awake. Another account's process (the ollama service) is hidden from /proc/pid/fd,
        // but NVML lists it, so an awake card with no visible holder is asked when it wakes, then after
        // 30, 60 and from then on 120 s while nobody is listed. The driver powers an unused card off
        // 7-26 s after the last touch (measured), so a gap that long never keeps it up by itself, and
        // the doubling still wins if the driver ever waits longer.
        // As root (the recorder) every holder is visible, so this ask is never needed there: it would
        // only touch the card at another moment than the TUI and keep it up longer.
        // "error": the driver failed to power the card off (nv_pmops_runtime_suspend in the kernel log),
        // and the kernel does not try again, so it stays on until runtime power management is reset
        g.state = if status.as_deref() == Some("error") { "can't sleep" } else if self.blind { "load unknown" } else { "idle" };
        if !held && (root || self.empty.is_some_and(|(t, n)| t.elapsed() < Duration::from_secs(30 << n.min(2)))) {
            return g;
        }
        // a failed look waits like an empty one, so a card in trouble is not asked at every refresh
        let wait = |e: &mut Option<(Instant, u32)>| *e = Some((Instant::now(), e.map_or(0, |e| e.1 + 1)));
        let nvml = Nvml::init();
        self.blind = nvml.is_err();
        let Ok(nvml) = nvml else {
            wait(&mut self.empty);
            g.state = "load unknown";
            return g;
        };
        let Ok(d) = nvml.device_by_pci_bus_id(addr) else {
            wait(&mut self.empty);
            return g;
        };
        // memory on every look, the one at wake included: it costs no extra touch
        if let Ok(m) = d.memory_info() {
            if self.vram.is_none_or(|(_, t)| t != m.total)
                && let Some(f) = vram_file(addr)
            {
                let _ = f.parent().map(fs::create_dir_all);
                let _ = fs::write(f, m.total.to_string());
            }
            self.vram = Some((m.used, m.total));
            g.vram = self.vram;
        }
        let running: Vec<_> = d.running_graphics_processes().into_iter().chain(d.running_compute_processes()).flatten().collect();
        if !held && running.is_empty() {
            wait(&mut self.empty);
            return g;
        }
        self.empty = None;
        g.state = "in use";
        g.busy = d.utilization_rates().ok().map(|u| u.gpu as f32);
        g.temp = d.temperature(TemperatureSensor::Gpu).ok().map(|t| t as f32);
        g.watts = d.power_usage().ok().map(|mw| mw as f64 / 1000.0);
        let by_pid: HashMap<i32, usize> = procs.iter().enumerate().map(|(i, p)| (p.pid, i)).collect();
        // NVML samples each process about twice a second: a faster refresh finds nothing new most times and
        // a slower one finds several, so keep the newest per process instead of adding up what came back
        for s in d.process_utilization_stats(self.seen).into_iter().flatten() {
            self.seen = self.seen.max(s.timestamp);
            let e = self.util.entry(s.pid as i32).or_insert((0.0, 0));
            if s.timestamp >= e.1 {
                *e = (s.sm_util as f32, s.timestamp);
            }
        }
        self.util.retain(|pid, _| running.iter().any(|p| p.pid as i32 == *pid));
        for (pid, (u, _)) in &self.util {
            if let Some(&i) = by_pid.get(pid) {
                procs[i].gpu += u;
            }
        }
        for p in running {
            if let (Some(&i), UsedGpuMemory::Used(b)) = (by_pid.get(&(p.pid as i32)), p.used_gpu_memory) {
                procs[i].vram += b;
            }
        }
        g
    }
}

/// Where an NVIDIA card's memory size is kept, so it shows while the card sleeps from the first frame.
fn vram_file(addr: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("lorg").join(format!("nvidia_vram-{addr}")))
}

/// Marketing name from the PCI ID database ("Radeon 680M"), else the PCI slot.
/// Reads only the cached vendor/device ids, so a sleeping card stays asleep.
fn pci_name(dev: &Path) -> String {
    let slot = dev.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let id = |f: &str| read(dev.join(f)).map(|v| v.trim_start_matches("0x").to_string());
    let (Some(vendor), Some(device)) = (id("vendor"), id("device")) else { return slot };
    // the second is where Debian's pci.ids package puts it
    let db = ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"].iter().find_map(|p| fs::read_to_string(p).ok()).unwrap_or_default();
    let mut in_vendor = false;
    // comment lines sit inside vendor blocks too, so they must not end one
    for l in db.lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
        if !l.starts_with('\t') {
            if in_vendor {
                break;
            }
            in_vendor = l.starts_with(&vendor);
        } else if in_vendor && !l.starts_with("\t\t") && l[1..].starts_with(&device) {
            let name = l[1 + device.len()..].trim();
            // "GA106M [GeForce RTX 3060 Mobile / Max-Q]" -> the part in brackets
            return name.rsplit_once('[').map_or(name, |(_, b)| b.trim_end_matches(']')).to_string();
        }
    }
    slot
}

/// "AMD Ryzen 7 7840HS w/ Radeon 780M Graphics" -> ("Ryzen 7 7840HS", "Radeon 780M").
fn cpu_name(s: &str) -> (String, Option<String>) {
    let radeon = s.split_once(" w/ ").map(|(_, g)| g.trim_end_matches(" Graphics").to_string());
    let s = [" w/ ", " with ", " CPU @"].iter().fold(s, |s, cut| s.split(cut).next().unwrap_or(s));
    (s.replace("AMD ", "").replace(" Processor", "").replace("(R)", "").replace("(TM)", ""), radeon)
}

fn read(p: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

fn read_num(p: impl AsRef<Path>) -> Option<u64> {
    read(p)?.parse().ok()
}

/// One client of a graphics card, from the DRM fdinfo of an open file.
#[derive(Default, Debug, PartialEq)]
struct Client {
    card: String, // PCI address
    id: String,   // the card, then the kernel's number for the client
    vram: u64,
    engines: Vec<(String, u64, u64)>, // name, busy, and out of how much: 0 where busy is in nanoseconds
}

/// What a process is a client of, and the numbers of the /dev/nvidia* it holds (u32::MAX for the likes of nvidiactl).
fn drm_usage(pid: i32) -> (Vec<Client>, Vec<u32>) {
    let (mut clients, mut nv): (Vec<Client>, _) = (Vec::new(), Vec::new());
    for e in fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten() {
        let Ok(t) = fs::read_link(e.path()) else { continue };
        let t = t.to_string_lossy();
        if let Some(n) = t.strip_prefix("/dev/nvidia") {
            nv.push(n.parse().unwrap_or(u32::MAX));
        } else if t.starts_with("/dev/dri/") {
            let Ok(info) = fs::read_to_string(format!("/proc/{pid}/fdinfo/{}", e.file_name().to_string_lossy())) else { continue };
            // the same client is often open several times
            if let Some(c) = parse_drm(&info).filter(|c| !clients.iter().any(|x| x.id == c.id)) {
                clients.push(c);
            }
        }
    }
    (clients, nv)
}

fn parse_drm(info: &str) -> Option<Client> {
    let get = |k: &str| info.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(':')).map(str::trim);
    let num = |v: &str| {
        let mut w = v.split_whitespace();
        let n = w.next().and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        n * match w.next() { Some("KiB") => 1 << 10, Some("MiB") => 1 << 20, _ => 1 }
    };
    let card = get("drm-pdev")?.to_string();
    let mut c = Client { id: format!("{card} {}", get("drm-client-id").unwrap_or_default()), card, ..Default::default() };
    for l in info.lines() {
        let Some((k, v)) = l.split_once(':') else { continue };
        if let Some(e) = k.strip_prefix("drm-engine-").filter(|e| !e.starts_with("capacity")) {
            c.engines.push((e.into(), num(v), 0));
        } else if let Some(e) = k.strip_prefix("drm-cycles-")
            && let Some(of) = get(&format!("drm-total-cycles-{e}"))
        {
            c.engines.push((e.into(), num(v), num(of))); // xe counts in clock cycles
        } else if ["drm-memory-vram", "drm-resident-vram", "drm-resident-vram0", "drm-resident-local0"].contains(&k) {
            c.vram = c.vram.max(num(v)); // amdgpu gives the first two, xe the third, i915 the last
        }
    }
    Some(c)
}

/// The kernel's way to write a set of cpus: "0-2,5" -> [0, 1, 2, 5].
fn cpu_list(s: &str) -> Vec<usize> {
    s.split(',')
        .filter_map(|r| {
            let (a, b) = r.split_once('-').unwrap_or((r, r));
            Some(a.trim().parse().ok()?..=b.trim().parse().ok()?)
        })
        .flatten()
        .collect()
}

/// Fans, then temperatures, each by its number: "temp10_input" -> (true, 10).
fn sensor_order(n: &str) -> (bool, u32) {
    (n.starts_with("temp"), n.chars().filter(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0))
}

/// Board chips list inputs that nothing is wired to, and those read 0, -62, -128 or 127 °C.
fn real_temp(c: f64) -> bool {
    c != 0.0 && c > -40.0 && c < 126.0
}

pub fn sensors(all: bool) -> Vec<Sensor> {
    let mut out = Vec::new();
    let Ok(dir) = fs::read_dir("/sys/class/hwmon") else { return out };
    let mut hw: Vec<PathBuf> = dir.flatten().map(|e| e.path()).collect();
    hw.sort();
    for h in hw {
        let mut chip = read(h.join("name")).unwrap_or_default();
        if !all && !["k10temp", "coretemp", "zenpower"].contains(&chip.as_str()) {
            continue;
        }
        if chip == "nvme"
            && let Some(d) = fs::read_link(h.join("device")).ok().and_then(|d| Some(d.file_name()?.to_string_lossy().into_owned())) {
                chip = d;
            }
        let Ok(files) = fs::read_dir(&h) else { continue };
        let mut names: Vec<String> = files
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| (n.starts_with("temp") || n.starts_with("fan")) && n.ends_with("_input"))
            .collect();
        // by number: as text temp10 comes before temp1, and temp1 is the one that speaks for the whole cpu
        names.sort_by_key(|n| sensor_order(n));
        for n in names {
            let Some(v) = read(h.join(&n)).and_then(|s| s.parse::<i64>().ok()) else { continue };
            let base = n.trim_end_matches("_input");
            let fan = n.starts_with("fan");
            let label = read(h.join(format!("{base}_label"))).unwrap_or_else(|| base.into());
            let limit = |k: &str| read(h.join(format!("{base}_{k}")))?.parse::<f64>().ok();
            let value = if fan { v as f64 } else { v as f64 / 1000.0 };
            let crit = if fan {
                limit("max").filter(|&m| m > 0.0)
            } else {
                // some NVMe sensors report a nonsense max (65261 °C): ignore limits past 200 °C
                limit("crit").or_else(|| limit("max")).map(|c| c / 1000.0).filter(|&c| c > 0.0 && c < 200.0)
            };
            if fan || real_temp(value) {
                out.push(Sensor { chip: chip.clone(), label, value, fan, crit });
            }
        }
    }
    out
}

pub fn users() -> HashMap<u32, String> {
    fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut f = l.split(':');
            let name = f.next()?;
            Some((f.nth(1)?.parse().ok()?, name.to_string()))
        })
        .collect()
}

/// The name of a user that is not in /etc/passwd (from a directory server, or made up by systemd for a
/// service), else the number, as for the users of a container.
pub fn user_name(uid: u32) -> String {
    let mut buf = [0u8; 4096];
    // SAFETY: getpwuid_r fills `pw` with pointers into `buf`, which outlives their use here; on failure
    // or no such user it leaves `found` null.
    unsafe {
        let mut pw: libc::passwd = std::mem::zeroed();
        let mut found = std::ptr::null_mut();
        libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut found);
        if found.is_null() { uid.to_string() } else { std::ffi::CStr::from_ptr(pw.pw_name).to_string_lossy().into_owned() }
    }
}

pub fn human(b: f64) -> String {
    let mut v = b;
    for u in ["B", "K", "M", "G"] {
        if v < 1024.0 {
            return if u == "B" { format!("{v:.0}{u}") } else { format!("{v:.1}{u}") };
        }
        v /= 1024.0;
    }
    format!("{v:.1}T")
}

pub fn fmt_time(ts: i64, f: &str) -> String {
    let fmt = std::ffi::CString::new(f).unwrap_or_default();
    let mut buf = [0u8; 64];
    // SAFETY: localtime_r/strftime write into the stack buffers given, sized as passed.
    let n = unsafe {
        let t = ts as libc::time_t;
        let mut tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        libc::strftime(buf.as_mut_ptr().cast(), buf.len(), fmt.as_ptr(), &tm)
    };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

// ---- per-process details --------------------------------------------------

pub struct Detail {
    pub start: u64, // as in Proc
    pub info: Vec<(&'static str, String)>,
    pub threads: Vec<String>,
    pub files: Vec<String>,
    pub maps: Vec<String>,
    pub env: Vec<String>,
}

pub fn detail(pid: i32, users: &HashMap<u32, String>) -> Option<Detail> {
    let p = Process::new(pid).ok()?;
    let st = p.stat().ok()?;
    let or_dash = |r: Option<String>| r.unwrap_or_else(|| "-".into());
    let tps = procfs::ticks_per_second();
    let uid = p.uid().unwrap_or(0);
    let parent = Process::new(st.ppid).and_then(|pp| pp.stat()).map(|s| s.comm).unwrap_or_default();
    let started = procfs::boot_time_secs().map(|b| (b + st.starttime / tps) as i64).unwrap_or(0);
    let unit = read(format!("/proc/{pid}/cgroup")).and_then(|c| c.lines().last()?.rsplit("::").next().map(String::from));
    let mut info = vec![
        ("name", st.comm.clone()),
        ("cmdline", or_dash(p.cmdline().ok().map(|v| v.join(" ")))),
        ("exe", or_dash(p.exe().ok().map(|x| x.display().to_string()))),
        ("cwd", or_dash(p.cwd().ok().map(|x| x.display().to_string()))),
        ("parent", format!("{} {parent}", st.ppid)),
        ("user", users.get(&uid).cloned().unwrap_or_else(|| uid.to_string())),
        ("cgroup", or_dash(unit)),
        ("state", st.state.to_string()),
        ("nice", st.nice.to_string()),
        ("threads", st.num_threads.to_string()),
        ("started", fmt_time(started, "%Y-%m-%d %H:%M:%S")),
        ("cpu time", format!("{:.1}s user, {:.1}s system", st.utime as f64 / tps as f64, st.stime as f64 / tps as f64)),
        ("memory", format!("{} resident, {} virtual", human((st.rss * procfs::page_size()) as f64), human(st.vsize as f64))),
        ("oom score", or_dash(read(format!("/proc/{pid}/oom_score")))),
        ("open fds", or_dash(p.fd_count().ok().map(|n| n.to_string()))),
    ];
    info.push(("disk io", p.io().map_or("hidden, sudo lorg shows it".into(), |io| format!("{} read, {} written", human(io.read_bytes as f64), human(io.write_bytes as f64)))));
    let threads = p
        .tasks()
        .map(|ts| {
            ts.flatten()
                .filter_map(|t| t.stat().ok())
                .map(|s| format!("{:>8}  {}  {:>8.1}s  {}", s.pid, s.state, (s.utime + s.stime) as f64 / tps as f64, s.comm))
                .collect()
        })
        .unwrap_or_default();
    let files = p
        .fd()
        .map(|fds| fds.flatten().map(|f| format!("{:>5}  {}", f.fd, target(&f.target))).collect())
        .unwrap_or_else(|e| vec![format!("{e} (run lorg as root to see other users' files)")]);
    let mut maps: Vec<String> = p
        .maps()
        .map(|m| {
            m.into_iter()
                .filter_map(|m| match m.pathname {
                    MMapPath::Path(x) => Some(x.display().to_string()),
                    _ => None,
                })
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        })
        .unwrap_or_default();
    maps.sort();
    let mut env: Vec<String> = p
        .environ()
        .map(|e| e.iter().map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy())).collect())
        .unwrap_or_default();
    env.sort();
    Some(Detail { start: st.starttime, info, threads, files, maps, env })
}

fn target(t: &FDTarget) -> String {
    match t {
        FDTarget::Path(p) => p.display().to_string(),
        FDTarget::Socket(i) => format!("socket:[{i}]"),
        FDTarget::Net(i) => format!("net:[{i}]"),
        FDTarget::Pipe(i) => format!("pipe:[{i}]"),
        FDTarget::AnonInode(s) => format!("anon_inode:{s}"),
        FDTarget::MemFD(s) => format!("memfd:{s}"),
        FDTarget::Other(s, i) => format!("{s}:[{i}]"),
        FDTarget::Unknown(a, b) => format!("{a}:{b}"),
    }
}

// ---- connections ----------------------------------------------------------

#[derive(Clone)]
pub struct Conn {
    pub proto: &'static str,
    pub local: SocketAddr,
    pub remote: SocketAddr,
    pub state: String,
    pub pid: i32, // 0 = not visible (another user's), or the kernel's own
    pub name: String,
}

pub fn connections(procs: &[Proc]) -> Vec<Conn> {
    let mut owner: HashMap<u64, i32> = HashMap::new();
    // a server's workers inherit its sockets, and the oldest that has one is the server. systemd is older
    // still, but only holds sockets for the services that it starts
    let mut oldest: Vec<&Proc> = procs.iter().collect();
    oldest.sort_by_key(|p| (p.name == "systemd", p.start, p.pid));
    for p in oldest {
        let Ok(dir) = fs::read_dir(format!("/proc/{}/fd", p.pid)) else { continue };
        for e in dir.flatten() {
            let ino = fs::read_link(e.path()).ok().and_then(|t| {
                t.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?.parse().ok()
            });
            if let Some(i) = ino {
                owner.entry(i).or_insert(p.pid);
            }
        }
    }
    let names: HashMap<i32, &str> = procs.iter().map(|p| (p.pid, p.name.as_str())).collect();
    // SAFETY: geteuid has no preconditions.
    let root = unsafe { libc::geteuid() } == 0;
    let mut out = Vec::new();
    let mut push = |proto, local, remote, state: String, inode| {
        let pid = owner.get(&inode).copied().unwrap_or(0);
        // closing connections (time_wait) have left their program and belong to no one; root sees every owner
        let name = names.get(&pid).unwrap_or(if inode == 0 || root { &"kernel" } else { &"?" }).to_string();
        out.push(Conn { proto, local, remote, state, pid, name });
    };
    for (proto, list) in [("tcp", procfs::net::tcp()), ("tcp6", procfs::net::tcp6())] {
        for e in list.into_iter().flatten() {
            push(proto, e.local_address, e.remote_address, format!("{:?}", e.state).to_lowercase(), e.inode);
        }
    }
    for (proto, list) in [("udp", procfs::net::udp()), ("udp6", procfs::net::udp6())] {
        for e in list.into_iter().flatten() {
            // UDP "close" means bound but unconnected
            let st = if e.state == procfs::net::UdpState::Close { "unconn".into() } else { format!("{:?}", e.state).to_lowercase() };
            push(proto, e.local_address, e.remote_address, st, e.inode);
        }
    }
    out
}

fn endpoint(a: &SocketAddr) -> String {
    match a {
        SocketAddr::V4(v) => format!("{}:{}", v.ip(), v.port()),
        SocketAddr::V6(v) => format!("[{}]:{}", v.ip(), v.port()),
    }
}

fn ss_args(c: &Conn) -> Vec<String> {
    let proto = if c.proto.starts_with("tcp") { "-t" } else { "-u" };
    let mut a: Vec<String> = ["ss", "-K", "-a", "-n", proto].map(String::from).into();
    // a listener has no far end to name, and its address alone also matches every client connected to it
    if c.state == "listen" {
        a.extend(["state".into(), "listening".into()]);
    }
    a.extend(["src".into(), endpoint(&c.local)]);
    if c.remote.port() != 0 {
        a.extend(["dst".into(), endpoint(&c.remote)]);
    }
    a
}

pub fn disconnect(c: &Conn) -> Result<String, String> {
    let out = privileged(&ss_args(c))?;
    // ss prints a header plus one line per socket it destroyed
    match out.lines().count() {
        0 | 1 => Err("no socket destroyed (already closed?)".into()),
        n => Ok(format!("destroyed {} socket(s)", n - 1)),
    }
}

// ---- actions --------------------------------------------------------------

/// Run as-is when root, else through pkexec (uses the session's polkit agent, never the tty).
pub fn privileged(args: &[String]) -> Result<String, String> {
    // SAFETY: geteuid has no preconditions.
    let mut c = if unsafe { libc::geteuid() } == 0 {
        Command::new(&args[0])
    } else {
        let mut c = Command::new("pkexec");
        c.arg("--disable-internal-agent").arg(&args[0]);
        c
    };
    let program = c.get_program().to_string_lossy().into_owned();
    let out = c.args(&args[1..]).stdin(Stdio::null()).output().map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { format!("{program} is not installed") } else { format!("{program}: {e}") })?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { format!("{} failed ({})", args[0], out.status) } else { err })
    }
}

/// `start` is the start time of the process that was asked about: the question can stay on screen long
/// enough for it to exit and its pid to go to another.
// ponytail: a pid reused while the pkexec dialog is open still gets it; a root helper with a pidfd would not
pub fn signal(pid: i32, start: u64, sig: i32) -> Result<(), String> {
    if Process::new(pid).and_then(|p| p.stat()).map(|s| s.starttime).ok() != Some(start) {
        return Err(format!("{pid} has exited"));
    }
    // SAFETY: kill has no memory-safety preconditions.
    if unsafe { libc::kill(pid, sig) } == 0 {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() != Some(libc::EPERM) {
        return Err(e.to_string());
    }
    privileged(&["kill".into(), format!("-{sig}"), pid.to_string()]).map(|_| ())
}

/// Move a process `by` steps of nice and return where it is now. In Linux each thread has its own, so
/// this moves every thread that has the main one's; one that the program set apart stays as it is.
pub fn renice(pid: i32, start: u64, by: i64) -> Result<i64, String> {
    let gone = || format!("{pid} has exited");
    let p = Process::new(pid).map_err(|_| gone())?;
    let old = p.stat().ok().filter(|s| s.starttime == start).ok_or_else(gone)?.nice;
    let nice = (old + by).clamp(-20, 19);
    let threads: Vec<i32> = p.tasks().map_err(|_| gone())?.flatten().filter(|t| t.stat().is_ok_and(|s| s.nice == old)).map(|t| t.tid).collect();
    let mut denied = Vec::new();
    for t in threads {
        // SAFETY: setpriority has no memory-safety preconditions.
        if unsafe { libc::setpriority(libc::PRIO_PROCESS, t as libc::id_t, nice as libc::c_int) } != 0 {
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::ESRCH) => {} // the thread has ended
                Some(libc::EPERM | libc::EACCES) => denied.push(t.to_string()),
                _ => return Err(e.to_string()),
            }
        }
    }
    if !denied.is_empty() {
        // without -n: busybox takes the number after it as a change, not as the new value
        privileged(&[vec!["renice".into(), nice.to_string(), "-p".into()], denied].concat())?;
    }
    Ok(nice)
}

// ---- who holds a file -----------------------------------------------------

pub struct Holder {
    pub pid: i32,
    pub name: String,
    pub kind: String, // "fd 3", "mapped", "cwd", "lock"
    pub what: String, // path, or the lock's type and mode
}

/// The kernel's mount and swap tables write a space, tab, newline and backslash in octal.
fn unescape(s: &str) -> String {
    s.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\")
}

/// Mounted drives, ZFS datasets and network folders as (mount point, device, filesystem): the usual
/// suspects when something "is busy" and will not unmount.
pub fn mounts() -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    for l in fs::read_to_string("/proc/self/mounts").unwrap_or_default().lines() {
        let f: Vec<&str> = l.split(' ').collect();
        // loop devices are snaps and images, never the drive someone is trying to eject
        let far = f.len() > 2 && ["zfs", "nfs", "nfs4", "cifs", "smb3", "ceph", "fuse.sshfs"].contains(&f[2]);
        if f.len() > 2 && (far || f[0].starts_with("/dev/") && !f[0].starts_with("/dev/loop")) {
            let m = (unescape(f[1]), unescape(f[0]), f[2].to_string());
            if !out.iter().any(|o| o.0 == m.0) {
                out.push(m);
            }
        }
    }
    out
}

/// Whether block device `dev` (nvme0n1p3, dm-0) lives on drive `disk`, looking through LUKS, LVM and RAID.
fn on_disk(dev: &str, disk: &str) -> bool {
    dev == disk
        || Path::new("/sys/block").join(disk).join(dev).exists()
        || fs::read_dir(format!("/sys/block/{dev}/slaves")).into_iter().flatten().flatten().any(|s| on_disk(&s.file_name().to_string_lossy(), disk))
}

/// The ZFS pools with a part on drive `disk`, by the name that udev read from it. A dataset's mount names
/// its pool and not a device.
fn pools(disk: &str) -> Vec<String> {
    let dir = Path::new("/sys/block").join(disk);
    let parts = fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.join("partition").exists());
    parts
        .chain([dir.clone()])
        .filter_map(|p| {
            let udev = fs::read_to_string(format!("/run/udev/data/b{}", read(p.join("dev"))?)).ok()?;
            let get = |k: &str| udev.lines().find_map(|l| l.strip_prefix(k));
            get("E:ID_FS_LABEL=").filter(|_| get("E:ID_FS_TYPE=") == Some("zfs_member")).map(String::from)
        })
        .collect()
}

/// Space on the filesystems mounted from these block devices, as (used, free, size) bytes like df,
/// each filesystem once however often it is mounted. None when nothing of them is mounted.
// ponytail: a ZFS pool or btrfs over several drives shows its whole space on each of them
pub fn space(blocks: &[String]) -> Option<(u64, u64, u64)> {
    let pools: Vec<String> = blocks.iter().flat_map(|b| pools(b)).collect();
    let mut seen = HashSet::new();
    let mut t: Option<(u64, u64, u64)> = None;
    for (at, dev, kind) in mounts() {
        let zfs = kind == "zfs" && pools.iter().any(|p| dev.split('/').next() == Some(p));
        // /dev/mapper/luks-… is a link to /dev/dm-0
        let real = if dev.starts_with("/dev/") { fs::canonicalize(&dev).unwrap_or_else(|_| dev.into()) } else { dev.into() };
        let part = real.file_name().unwrap_or_default().to_string_lossy();
        let ours = zfs || real.starts_with("/dev") && blocks.iter().any(|b| on_disk(&part, b));
        if !ours || !seen.insert(real.clone()) {
            continue;
        }
        let Ok(c) = std::ffi::CString::new(at) else { continue };
        let mut v: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut v) } != 0 {
            continue;
        }
        #[allow(clippy::unnecessary_cast)] // narrower on 32-bit
        let (f, blocks, bfree, bavail) = (v.f_frsize as u64, v.f_blocks as u64, v.f_bfree as u64, v.f_bavail as u64);
        let used = (blocks - bfree) * f;
        let a = t.get_or_insert((0, 0, 0));
        a.0 += used;
        if zfs {
            // the datasets of a pool all offer the same free space
            a.1 = a.1.max(bavail * f);
            a.2 = a.0 + a.1;
        } else {
            a.1 += bavail * f;
            a.2 += blocks * f;
        }
    }
    t
}

/// Where the file at `t` is in this machine's mounts: its filesystem's device number, and every path that
/// leads to it, as bind mounts and subvolumes mounted twice give it several. `t` itself is the first.
fn aliases(t: &Path, mounts: &[(String, PathBuf, PathBuf)]) -> (String, Vec<PathBuf>) {
    let mut out = vec![t.to_path_buf()];
    // the deepest mount holds it, and of two on one point the later, which covers the other
    let Some((dev, root, at)) = mounts.iter().filter(|m| t.starts_with(&m.2)).max_by_key(|m| m.2.components().count()) else { return (String::new(), out) };
    let inside = root.join(t.strip_prefix(at).unwrap_or(t));
    for m in mounts.iter().filter(|m| m.0 == *dev) {
        if let Ok(rest) = inside.strip_prefix(&m.1) {
            let p = m.2.join(rest);
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    (dev.clone(), out)
}

/// /proc/self/mountinfo as (device number, folder of the filesystem that is mounted, mount point).
fn mountinfo(text: &str) -> Vec<(String, PathBuf, PathBuf)> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split(' ').skip(2);
            Some((f.next()?.to_string(), unescape(f.next()?).into(), unescape(f.next()?).into()))
        })
        .collect()
}

pub fn holders(target: &Path, procs: &[Proc]) -> Result<Vec<Holder>, String> {
    let t = fs::canonicalize(target).map_err(|e| format!("{}: {e}", target.display()))?;
    let meta = fs::metadata(&t).map_err(|e| format!("{}: {e}", t.display()))?;
    let mounted = mountinfo(&fs::read_to_string("/proc/self/mountinfo").unwrap_or_default());
    let (dev, names) = aliases(&t, &mounted);
    let within = |x: &Path| names.iter().any(|n| x.starts_with(n));
    let mut out = Vec::new();
    let mut hidden = HashSet::new(); // processes that do not show us their files
    for pr in procs {
        let Ok(p) = Process::new(pr.pid) else { continue };
        let mut add = |kind: String, what: String| out.push(Holder { pid: pr.pid, name: pr.name.clone(), kind, what });
        let fds = p.fd();
        if fds.is_err() {
            hidden.insert(pr.pid);
        }
        let mut locks = HashSet::new();
        for f in fds.into_iter().flatten().flatten() {
            let FDTarget::Path(x) = &f.target else { continue };
            if !within(x) {
                continue;
            }
            add(format!("fd {}", f.fd), x.display().to_string());
            // "lock:	1: FLOCK  ADVISORY  WRITE 168934 00:26:12258852 0 EOF"; one held through two fds is one lock
            for l in fs::read_to_string(format!("/proc/{}/fdinfo/{}", pr.pid, f.fd)).unwrap_or_default().lines() {
                let l: Vec<&str> = l.strip_prefix("lock:").unwrap_or_default().split_whitespace().skip(1).collect();
                if let [kind, _, mode, ..] = l[..]
                    && locks.insert(l.join(" "))
                {
                    let file = if meta.is_file() { String::new() } else { format!("  {}", x.display()) };
                    add("lock".into(), format!("{}, {}{file}", kind.trim_end_matches("LCK").to_lowercase(), mode.to_lowercase()));
                }
            }
        }
        if let Ok(c) = p.cwd()
            && within(&c)
        {
            add("cwd".into(), c.display().to_string());
        }
        let mut seen = HashSet::new();
        for m in p.maps().into_iter().flatten() {
            if let MMapPath::Path(x) = m.pathname
                && within(&x) && seen.insert(x.clone()) {
                    add("mapped".into(), x.display().to_string());
                }
        }
    }
    // everyone may read the kernel's own list of locks, so it speaks for the hidden ones. It names the
    // filesystem's device, which on btrfs is not the one stat gives
    if meta.is_file() {
        for l in procfs::locks().into_iter().flatten() {
            if let Some(pid) = l.pid.filter(|p| hidden.contains(p))
                && l.inode == meta.ino() && format!("{}:{}", l.devmaj, l.devmin) == dev {
                    let name = procs.iter().find(|p| p.pid == pid).map_or("?".into(), |p| p.name.clone());
                    out.push(Holder { pid, name, kind: "lock".into(), what: format!("{:?}, {:?}", l.lock_type, l.kind).to_lowercase() });
                }
        }
    }
    // what keeps it busy without being a process: mounts inside it, images mounted from it, swap on it
    let mut kernel = |kind: String, what: String| out.push(Holder { pid: 0, name: "kernel".into(), kind, what });
    let mut inner: Vec<&PathBuf> = mounted.iter().map(|m| &m.2).filter(|m| **m != t && m.starts_with(&t)).collect();
    inner.sort();
    inner.dedup();
    for m in inner {
        kernel("mount".into(), m.display().to_string());
    }
    for e in fs::read_dir("/sys/block").into_iter().flatten().flatten() {
        if let Some(f) = read(e.path().join("loop/backing_file")).filter(|f| within(Path::new(f))) {
            kernel(e.file_name().to_string_lossy().into_owned(), f);
        }
    }
    for l in fs::read_to_string("/proc/swaps").unwrap_or_default().lines().skip(1) {
        let f = unescape(l.split_whitespace().next().unwrap_or_default());
        if within(Path::new(&f)) {
            kernel("swap".into(), f);
        }
    }
    Ok(out)
}

// ---- SMART over udisks (no root needed) -----------------------------------

pub struct Disk {
    pub model: String,
    pub id: String,          // udisks drive name, model and serial: stable when nvme0/nvme1 swap between boots
    pub ctrl: String,        // nvme0
    pub blocks: Vec<String>, // nvme0n1
    pub warnings: Vec<String>,
    pub hours: Option<u64>,
    pub a: HashMap<String, u64>, // udisks' NVMe attributes, or the few that match for SATA; temperatures in kelvin. Empty when there is no SMART
    pub space: Option<(u64, u64, u64)>, // see `space`
}

impl Disk {
    pub fn get(&self, k: &str) -> u64 {
        self.a.get(k).copied().unwrap_or(0)
    }
    /// The drive itself reports a critical warning.
    pub fn failing(&self) -> bool {
        !self.warnings.is_empty()
    }
    /// Media errors, little spare left, or near the end of its rated life.
    pub fn worn(&self) -> bool {
        self.get("media_errors") > 0 || self.get("avail_spare").min(100) < self.get("spare_thresh") || self.get("percent_used") >= 90
    }
}

const UD: &str = "org.freedesktop.UDisks2";
const NVME: &str = "org.freedesktop.UDisks2.NVMe.Controller";

fn bus(args: &[&str]) -> Option<serde_json::Value> {
    let out = Command::new("busctl").args(["--timeout=2", "--json=short"]).args(args).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| serde_json::from_slice(&out.stdout).ok()).flatten()
}

/// The block device behind an entry of /sys/class/nvme/nvme0. With multipath, on for some ordinary drives
/// too, the entry is one path to it: "nvme0c1n1" -> "nvme0n1". None for partitions and everything else.
fn nvme_block(entry: &str) -> Option<String> {
    let (drive, ns) = entry.strip_prefix("nvme")?.split_once('n')?;
    let drive = drive.split('c').next()?;
    ns.parse::<u32>().is_ok().then(|| format!("nvme{drive}n{ns}"))
}

/// (controller, model, serial, block devices) from sysfs, to tie udisks drives to kernel names.
fn nvme_ctrls() -> Vec<(String, String, String, Vec<String>)> {
    let mut out = Vec::new();
    for e in fs::read_dir("/sys/class/nvme").into_iter().flatten().flatten() {
        let ctrl = e.file_name().to_string_lossy().into_owned();
        let [model, serial] = ["model", "serial"].map(|f| read(e.path().join(f)).unwrap_or_default());
        let mut blocks: Vec<String> = fs::read_dir(e.path())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|b| nvme_block(&b.file_name().to_string_lossy()))
            .collect();
        blocks.sort();
        out.push((ctrl, model, serial, blocks));
    }
    out.sort();
    out
}

/// SMART of a SATA drive, or None when udisks has none: warnings, hours and the attributes that NVMe has too.
type Smart = (Vec<String>, Option<u64>, HashMap<String, u64>);
fn ata(block: &str) -> Option<Smart> {
    let drive = bus(&["get-property", UD, &format!("/org/freedesktop/UDisks2/block_devices/{block}"), "org.freedesktop.UDisks2.Block", "Drive"])?;
    let drive = drive["data"].as_str()?;
    let get = |p: &str| bus(&["get-property", UD, drive, "org.freedesktop.UDisks2.Drive.Ata", p]).map(|v| v["data"].clone());
    if get("SmartUpdated")?.as_u64()? == 0 {
        return None; // never read: switched off, or a USB bridge that does not pass it on
    }
    let failing = get("SmartFailing").and_then(|v| v.as_bool()) == Some(true);
    let mut a = HashMap::new();
    // -1 where the drive does not count them
    a.insert("media_errors".into(), get("SmartNumBadSectors").and_then(|v| v.as_u64()).unwrap_or(0));
    a.extend(get("SmartTemperature").and_then(|v| v.as_f64()).filter(|&k| k > 0.0).map(|k| ("temperature".into(), k.round() as u64)));
    Some((if failing { vec!["failing".into()] } else { vec![] }, get("SmartPowerOnSeconds").and_then(|v| v.as_u64()).filter(|&s| s > 0).map(|s| s / 3600), a))
}

/// Every drive: NVMe with its SMART from udisks, then the others, and all of them where udisks is
/// missing, with just what sysfs knows. Slow when udisks is: call it off the main thread.
pub fn smart() -> Vec<Disk> {
    let list = Command::new("busctl").args(["--timeout=2", "--list", "tree", UD]).output().map(|o| o.stdout).unwrap_or_default();
    let ctrls = nvme_ctrls();
    let mut out = Vec::new();
    for path in String::from_utf8_lossy(&list).lines().filter(|l| l.contains("/drives/")) {
        let path = path.trim();
        let Some(attrs) = bus(&["call", UD, path, NVME, "SmartGetAttributes", "a{sv}", "0"]) else { continue };
        let model = bus(&["get-property", UD, path, "org.freedesktop.UDisks2.Drive", "Model"])
            .and_then(|v| v["data"].as_str().map(|s| s.trim().to_string()))
            .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path).into());
        let warnings = bus(&["get-property", UD, path, NVME, "SmartCriticalWarning"])
            .and_then(|v| v["data"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()))
            .unwrap_or_default();
        let hours = bus(&["get-property", UD, path, NVME, "SmartPowerOnHours"]).and_then(|v| v["data"].as_u64());
        let a = attrs["data"][0]
            .as_object()
            .map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), v["data"].as_u64()?))).collect())
            .unwrap_or_default();
        let serial = bus(&["get-property", UD, path, "org.freedesktop.UDisks2.Drive", "Serial"]).and_then(|v| v["data"].as_str().map(|s| s.trim().to_string())).unwrap_or_default();
        // two drives can share a model, so the serial decides; the model will do when only one has it
        let twins: Vec<_> = ctrls.iter().filter(|c| c.1 == model).collect();
        let (ctrl, blocks) = twins.iter().find(|c| !serial.is_empty() && c.2 == serial).or(twins.first().filter(|_| twins.len() == 1)).map(|c| (c.0.clone(), c.3.clone())).unwrap_or_default();
        let id = path.rsplit('/').next().unwrap_or(path).to_string();
        out.push(Disk { model, id, ctrl, blocks, warnings, hours, a, space: None });
    }
    // a device behind it means a real disk, as for the I/O rates
    let mut rest: Vec<String> = fs::read_dir("/sys/block").into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    rest.retain(|n| Path::new("/sys/block").join(n).join("device").exists() && !out.iter().any(|d| d.blocks.contains(n)));
    rest.sort();
    for n in rest {
        let dev = Path::new("/sys/block").join(&n).join("device");
        let model = read(dev.join("model")).or_else(|| read(dev.join("name"))).unwrap_or_else(|| "disk".into());
        let ctrl = n.rsplit_once('n').filter(|_| n.starts_with("nvme")).map_or(n.as_str(), |x| x.0).to_string();
        let (warnings, hours, a) = Some(&n).filter(|n| n.starts_with("sd") && !list.is_empty()).and_then(|n| ata(n)).unwrap_or_default();
        out.push(Disk { model, id: n.clone(), ctrl, blocks: vec![n], warnings, hours, a, space: None });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks() {
        let info = "drm-driver:\tamdgpu\ndrm-pdev:\t0000:06:00.0\ndrm-client-id:\t52\ndrm-engine-gfx:\t1500 ns\ndrm-engine-compute:\t500 ns\ndrm-engine-capacity-gfx:\t2\ndrm-memory-vram:\t12 KiB\n";
        let engines = vec![("gfx".into(), 1500, 0), ("compute".into(), 500, 0)];
        assert_eq!(parse_drm(info), Some(Client { card: "0000:06:00.0".into(), id: "0000:06:00.0 52".into(), vram: 12 * 1024, engines }));
        let xe = parse_drm("drm-pdev:\t0000:03:00.0\ndrm-client-id:\t7\ndrm-resident-vram0:\t3 MiB\ndrm-cycles-rcs:\t25\ndrm-total-cycles-rcs:\t100\n").unwrap();
        assert_eq!((xe.vram, xe.engines), (3 << 20, vec![("rcs".into(), 25, 100)]));
        assert_eq!(cpu_list("0-2,5,8-9"), [0, 1, 2, 5, 8, 9]);
        assert_eq!([-62.0, 0.0, 41.5, 127.0].map(real_temp), [false, false, true, false]);
        // the shared supply less the cores; nothing without the cores or for another version
        let mut m = [0xff; 120];
        m[2..4].copy_from_slice(&[2, 1]);
        m[46..48].copy_from_slice(&34600u16.to_le_bytes());
        assert_eq!(igpu_watts(&m), None);
        m[48..50].copy_from_slice(&12000u16.to_le_bytes());
        m[50..52].copy_from_slice(&600u16.to_le_bytes());
        assert_eq!((igpu_watts(&m), igpu_watts(&m[..40])), (Some(22.0), None));
        m[2] = 3;
        assert_eq!(igpu_watts(&m), None);
        // one battery in charge units with a negative current, one in energy units
        let ah = battery(|f| Some(match f { "charge_now" => "2000000", "charge_full" => "4000000", "charge_full_design" => "5000000", "voltage_min_design" => "10000000", "voltage_now" => "11000000", "current_now" => "-1000000", "status" => "Discharging", "capacity" => "50", _ => return None }.into()));
        assert_eq!((ah.now, ah.full, ah.design, ah.watts), (20.0, 40.0, 50.0, 11.0));
        let wh = battery(|f| Some(match f { "energy_now" => "10000000", "energy_full" => "10000000", "status" => "Full", "capacity" => "100", _ => return None }.into()));
        let two = both(wh, ah);
        assert_eq!((two.pct, two.status.as_str(), two.watts), (60.0, "discharging", 11.0));
        assert_eq!(cpu_name("AMD Ryzen 7 7840HS w/ Radeon 780M Graphics"), ("Ryzen 7 7840HS".into(), Some("Radeon 780M".into())));
        assert_eq!(cpu_name("AMD Ryzen 7 6800H with Radeon Graphics"), ("Ryzen 7 6800H".into(), None));
        assert_eq!(cpu_name("Intel(R) Core(TM) i7-8650U CPU @ 1.90GHz").0, "Intel Core i7-8650U");
        assert_eq!(human(512.0), "512B");
        assert_eq!(human(1536.0), "1.5K");
        let c = Conn {
            proto: "tcp6",
            local: "[::1]:631".parse().unwrap(),
            remote: "[::1]:5555".parse().unwrap(),
            state: "established".into(),
            pid: 1,
            name: "x".into(),
        };
        assert_eq!(ss_args(&c).join(" "), "ss -K -a -n -t src [::1]:631 dst [::1]:5555");
        // a listener goes alone, not with everyone connected to its address
        let l = Conn { remote: "[::]:0".parse().unwrap(), state: "listen".into(), ..c };
        assert_eq!(ss_args(&l).join(" "), "ss -K -a -n -t state listening src [::1]:631");
        // the cpu package is temp1, and must not come after core 8's temp10
        let mut n = ["temp10_input", "temp2_input", "temp1_input", "fan1_input"];
        n.sort_by_key(|n| sensor_order(n));
        assert_eq!(n, ["fan1_input", "temp1_input", "temp2_input", "temp10_input"]);
        assert_eq!(["nvme0n1", "nvme0c1n1", "nvme0n1p2", "ng0n1", "hwmon3"].map(nvme_block), [Some("nvme0n1".into()), Some("nvme0n1".into()), None, None, None]);
        // a folder bound elsewhere is found under both names, and a second subvolume is not mixed in
        let m = mountinfo("1 0 0:38 /root / rw - btrfs x rw\n2 1 0:38 /home /home rw - btrfs x rw\n3 1 0:38 /home/me/a\\040b /mnt/b rw - btrfs x rw\n");
        let (dev, names) = aliases(Path::new("/mnt/b/f"), &m);
        assert_eq!((dev.as_str(), names), ("0:38", vec!["/mnt/b/f".into(), "/home/me/a b/f".into()]));
        assert_eq!(aliases(Path::new("/etc/x"), &m).1, [PathBuf::from("/etc/x")]);
    }
}
