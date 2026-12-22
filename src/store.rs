use crate::sample::Sampler;
use rusqlite::{params, Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const INTERVAL: Duration = Duration::from_secs(15);
const KEEP: i64 = 30 * 86400;

pub fn path() -> PathBuf {
    std::env::var_os("LORG_DB").map_or_else(|| "/var/lib/lorg/history.db".into(), PathBuf::from)
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

// ponytail: raw 15 s rows kept 30 days, no rollup (~100 MB when full on a mostly idle laptop); add minute rollups if it grows past that.
pub fn record() -> rusqlite::Result<()> {
    let p = path();
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let db = Connection::open(&p)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS sys(ts INTEGER PRIMARY KEY, cpu REAL, mem REAL, swap REAL, gpu REAL,
             cpu_t REAL, gpu_t REAL, rx REAL, tx REAL, rd REAL, wr REAL, igpu REAL, dgpu REAL);
         CREATE TABLE IF NOT EXISTS proc(ts INTEGER, name TEXT, pid INTEGER, cpu REAL, rss INTEGER, io REAL, gpu REAL);
         CREATE INDEX IF NOT EXISTS proc_ts ON proc(ts);
         CREATE TABLE IF NOT EXISTS boot_errs(boot TEXT, drive TEXT, errs INTEGER, PRIMARY KEY(boot, drive));",
    )?;
    // each card's own load, added 2026-12-21; until then only the higher of the two was kept in gpu.
    // Fails, harmlessly, once the column is there
    for c in ["igpu", "dgpu"] {
        let _ = db.execute(&format!("ALTER TABLE sys ADD COLUMN {c} REAL"), []);
    }
    let mut s = Sampler::new();
    s.sample(false);
    let mut based = false;
    for n in 0u64.. {
        // each drive's error log count as early in the boot as we run, so the TUI can show what
        // came after; the first value of a boot wins if the recorder restarts. Retried until
        // udisks answers, which it may not yet do this early in boot.
        if !based {
            // only the drives with SMART: without it udisks has not answered yet, or never will
            let mut disks = crate::sample::smart();
            disks.retain(|d| !d.a.is_empty());
            for d in &disks {
                db.execute("INSERT OR IGNORE INTO boot_errs VALUES (?1,?2,?3)", params![boot_id(), d.id, d.get("num_err_log_entries") as i64])?;
            }
            based = !disks.is_empty();
        }
        std::thread::sleep(INTERVAL);
        let (sys, mut procs) = s.sample(false);
        let ts = now();
        let pct = |(u, t): (u64, u64)| if t > 0 { u as f64 / t as f64 * 100.0 } else { 0.0 };
        let (rd, wr) = sys.disks.iter().fold((0.0, 0.0), |a, d| (a.0 + d.1, a.1 + d.2));
        let tx = db.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO sys(ts, cpu, mem, swap, gpu, cpu_t, gpu_t, rx, tx, rd, wr, igpu, dgpu) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![ts, sys.cpu, pct(sys.mem), pct(sys.swap), sys.gpu_busy(), sys.cpu_temp(), sys.gpu_temp(), sys.net.0, sys.net.1, rd, wr, sys.busy("igpu"), sys.busy("dgpu")],
        )?;
        // keep whoever was top by cpu, memory, io or gpu this interval
        let mut keep = HashSet::new();
        procs.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
        keep.extend(procs.iter().take(15).filter(|p| p.cpu >= 0.1).map(|p| p.pid));
        procs.sort_by(|a, b| b.rss.cmp(&a.rss));
        keep.extend(procs.iter().take(5).map(|p| p.pid));
        procs.sort_by(|a, b| (b.io_r + b.io_w).total_cmp(&(a.io_r + a.io_w)));
        keep.extend(procs.iter().take(5).filter(|p| p.io_r + p.io_w > 0.0).map(|p| p.pid));
        procs.sort_by(|a, b| b.gpu.total_cmp(&a.gpu));
        keep.extend(procs.iter().take(5).filter(|p| p.gpu > 0.0).map(|p| p.pid));
        {
            let mut ins = tx.prepare_cached("INSERT INTO proc VALUES (?1,?2,?3,?4,?5,?6,?7)")?;
            for p in procs.iter().filter(|p| keep.contains(&p.pid)) {
                ins.execute(params![ts, p.name, p.pid, p.cpu, p.rss as i64, p.io_r + p.io_w, p.gpu])?;
            }
        }
        tx.commit()?;
        // hourly, but first after five minutes, not at once: at boot a clock that is ahead, not yet set from
        // the network, would make everything look older than 30 days and delete it
        if n % 240 == 20 {
            db.execute("DELETE FROM sys WHERE ts < ?1", [ts - KEEP])?;
            db.execute("DELETE FROM proc WHERE ts < ?1", [ts - KEEP])?;
            db.execute("DELETE FROM boot_errs WHERE boot NOT IN (SELECT boot FROM boot_errs ORDER BY rowid DESC LIMIT 100)", [])?;
        }
    }
    Ok(())
}

pub fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id").map(|s| s.trim().to_string()).unwrap_or_default()
}

/// Each drive's error log count when the recorder first saw it this boot. Empty when it has not.
pub fn boot_errs() -> HashMap<String, u64> {
    let Some(db) = open() else { return HashMap::new() };
    let Ok(mut q) = db.prepare("SELECT drive, errs FROM boot_errs WHERE boot = ?1") else { return HashMap::new() };
    q.query_map([boot_id()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

pub fn open() -> Option<Connection> {
    let db = Connection::open_with_flags(path(), OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    db.busy_timeout(Duration::from_secs(2)).ok()?;
    Some(db)
}

#[derive(Clone, Copy, Default)]
pub struct Point {
    pub cpu: f64,
    pub mem: f64,
    pub igpu: f64,
    pub dgpu: f64,
    pub temp: f64,
}

/// `n` buckets covering [from, to); None where nothing was recorded.
pub fn series(db: &Connection, from: i64, to: i64, n: usize) -> Vec<Option<Point>> {
    let mut out = vec![None; n];
    // rows from before the split have no per-card load and read as 0: which card the old gpu value came from is unknown
    let q = "SELECT (ts - ?1) * ?3 / (?2 - ?1) AS b, avg(cpu), avg(mem), avg(coalesce(igpu, 0)), avg(coalesce(dgpu, 0)), avg(coalesce(cpu_t, 0))
             FROM sys WHERE ts >= ?1 AND ts < ?2 GROUP BY b";
    if let Ok(mut st) = db.prepare_cached(q) {
        let rows = st.query_map(params![from, to, n as i64], |r| {
            Ok((r.get::<_, i64>(0)?, Point { cpu: r.get(1)?, mem: r.get(2)?, igpu: r.get(3)?, dgpu: r.get(4)?, temp: r.get(5)? }))
        });
        for (b, p) in rows.into_iter().flatten().flatten() {
            if let Some(slot) = out.get_mut(b as usize) {
                *slot = Some(p);
            }
        }
    }
    out
}

pub struct Top {
    pub name: String,
    pub cpu: f64,
    pub rss: i64,
    pub io: f64,
    pub gpu: f64,
    pub pids: i64,
}

/// Busiest programs in [from, to), averaged over every sample in the window (absent = 0).
pub fn top(db: &Connection, from: i64, to: i64) -> Vec<Top> {
    let samples: f64 = db
        .query_row("SELECT count(*) FROM sys WHERE ts >= ?1 AND ts < ?2", [from, to], |r| r.get::<_, i64>(0))
        .map_or(1.0, |n| n.max(1) as f64);
    let q = "SELECT name, sum(cpu), max(rss), sum(io), max(gpu), count(DISTINCT pid)
             FROM proc WHERE ts >= ?1 AND ts < ?2 GROUP BY name ORDER BY sum(cpu) DESC LIMIT 100";
    let Ok(mut st) = db.prepare_cached(q) else { return vec![] };
    st.query_map([from, to], |r| {
        Ok(Top {
            name: r.get(0)?,
            cpu: r.get::<_, f64>(1)? / samples,
            rss: r.get(2)?,
            io: r.get::<_, f64>(3)? / samples,
            gpu: r.get(4)?,
            pids: r.get(5)?,
        })
    })
    .map(|rows| rows.flatten().collect())
    .unwrap_or_default()
}
