use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const HOT: f64 = 102.0;
pub const COOL: f64 = 95.0;
const CHECK_EVERY: Duration = Duration::from_secs(2);
const HOT_CHECKS: u32 = 2;
const COOL_CHECKS: u32 = 15;

pub struct Thermal {
    zones: Vec<PathBuf>,
    cooling_states: Vec<PathBuf>,
    bcl_alarms: Vec<PathBuf>,
}

impl Thermal {
    pub fn system() -> Self {
        Self::find(Path::new("/sys/class/thermal"), Path::new("/sys/class/hwmon"))
    }

    pub fn find(thermal_base: &Path, hwmon_base: &Path) -> Self {
        let zone_dirs: Vec<PathBuf> = fs::read_dir(thermal_base)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("thermal_zone")))
            .filter(|p| {
                let kind = fs::read_to_string(p.join("type")).unwrap_or_default();
                kind.starts_with("cpu") || kind.starts_with("gpuss") || kind.starts_with("video")
            })
            .collect();

        let zones = zone_dirs.iter().map(|p| p.join("temp")).collect();

        let mut seen = HashSet::new();
        let mut cooling_states = Vec::new();
        let mut add_cdev = |dir: PathBuf| {
            let key = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            if seen.insert(key) {
                cooling_states.push(dir.join("cur_state"));
            }
        };

        for path in fs::read_dir(thermal_base).into_iter().flatten().flatten().map(|e| e.path()) {
            if !path.file_name().is_some_and(|n| n.to_string_lossy().starts_with("cooling_device")) {
                continue;
            }
            let kind = fs::read_to_string(path.join("type")).unwrap_or_default();
            if is_throttle_cooling_device(&kind) {
                add_cdev(path);
            }
        }

        for zone in &zone_dirs {
            for entry in fs::read_dir(zone).into_iter().flatten().flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let Some(digits) = name.strip_prefix("cdev") else { continue };
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                let trip_path = zone.join(format!("{name}_trip_point"));
                let Ok(trip_text) = fs::read_to_string(trip_path) else { continue };
                let Ok(trip) = trip_text.trim().parse::<u32>() else { continue };
                let trip_type = fs::read_to_string(zone.join(format!("trip_point_{trip}_type"))).unwrap_or_default();
                if trip_type.trim() != "passive" {
                    continue;
                }
                let cdev = entry.path();
                let kind = fs::read_to_string(cdev.join("type")).unwrap_or_default();
                if kind.trim().to_ascii_lowercase().contains("fan") {
                    continue;
                }
                add_cdev(cdev);
            }
        }

        let bcl_alarms = fs::read_dir(hwmon_base)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| is_bcl_hwmon(p))
            .flat_map(|p| {
                fs::read_dir(p)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|f| f.file_name().is_some_and(|n| n.to_string_lossy().ends_with("_alarm")))
            })
            .collect();

        Self { zones, cooling_states, bcl_alarms }
    }

    pub fn hottest(&self) -> Option<f64> {
        self.zones
            .iter()
            .filter_map(|p| fs::read_to_string(p).ok()?.trim().parse::<i64>().ok())
            .max()
            .map(|milli| milli as f64 / 1000.0)
    }

    pub fn throttling(&self) -> bool {
        self.cooling_states
            .iter()
            .any(|p| fs::read_to_string(p).ok().and_then(|s| s.trim().parse::<i64>().ok()).is_some_and(|v| v > 0))
    }

    pub fn bcl_alarm(&self) -> bool {
        self.bcl_alarms
            .iter()
            .any(|p| fs::read_to_string(p).ok().and_then(|s| s.trim().parse::<i64>().ok()).is_some_and(|v| v > 0))
    }
}

fn is_throttle_cooling_device(kind: &str) -> bool {
    let kind = kind.trim().to_ascii_lowercase();
    if kind.contains("fan") {
        return false;
    }
    [
        "cpufreq",
        "thermal-cpufreq",
        "devfreq",
        "thermal-devfreq",
        "cpuidle",
        "thermal-cpuidle",
        "gpu",
        "kgsl",
    ]
    .iter()
    .any(|prefix| kind.starts_with(prefix))
}

fn is_bcl_hwmon(dir: &Path) -> bool {
    [dir.join("uevent"), dir.join("device/uevent")].iter().any(|p| {
        fs::read_to_string(p).is_ok_and(|text| {
            text.lines().any(|line| line.starts_with("OF_COMPATIBLE_") && line.contains("bcl"))
        })
    })
}

#[derive(Debug, PartialEq)]
pub enum Change {
    Throttled(Option<f64>),
    Hot(f64),
    PowerLimit,
    Cooled(Option<f64>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reason {
    Throttled,
    Hot,
    PowerLimit,
}

pub struct Backoff {
    thermal: Thermal,
    backed_off: Option<Reason>,
    throttle_streak: u32,
    hot_streak: u32,
    cool_streak: u32,
    next_check: Instant,
}

impl Backoff {
    pub fn new(thermal: Thermal) -> Self {
        Self {
            thermal,
            backed_off: None,
            throttle_streak: 0,
            hot_streak: 0,
            cool_streak: 0,
            next_check: Instant::now(),
        }
    }

    pub fn check(&mut self, now: Instant) -> Option<Change> {
        if now < self.next_check {
            return None;
        }
        self.next_check = now + CHECK_EVERY;
        let alarm = self.thermal.bcl_alarm();
        let throttling = self.thermal.throttling();
        let celsius = self.thermal.hottest();

        let Some(mut reason) = self.backed_off else {
            if alarm {
                self.backed_off = Some(Reason::PowerLimit);
                self.throttle_streak = 0;
                self.hot_streak = 0;
                self.cool_streak = 0;
                return Some(Change::PowerLimit);
            }
            self.throttle_streak = if throttling { self.throttle_streak + 1 } else { 0 };
            self.hot_streak = if celsius.is_some_and(|c| c >= HOT) { self.hot_streak + 1 } else { 0 };
            if self.throttle_streak >= HOT_CHECKS {
                self.backed_off = Some(Reason::Throttled);
                self.throttle_streak = 0;
                self.hot_streak = 0;
                self.cool_streak = 0;
                return Some(Change::Throttled(celsius));
            }
            if self.hot_streak >= HOT_CHECKS {
                if let Some(c) = celsius {
                    self.backed_off = Some(Reason::Hot);
                    self.throttle_streak = 0;
                    self.hot_streak = 0;
                    self.cool_streak = 0;
                    return Some(Change::Hot(c));
                }
            }
            return None;
        };

        if celsius.is_some_and(|c| c >= HOT) {
            reason = Reason::Hot;
            self.backed_off = Some(Reason::Hot);
        }
        let temp_ok = match reason {
            Reason::Hot => celsius.is_none_or(|c| c <= COOL),
            Reason::Throttled | Reason::PowerLimit => celsius.is_none_or(|c| c < HOT),
        };
        if !alarm && !throttling && temp_ok {
            self.cool_streak += 1;
            if self.cool_streak >= COOL_CHECKS {
                self.backed_off = None;
                self.cool_streak = 0;
                return Some(Change::Cooled(celsius));
            }
        } else {
            self.cool_streak = 0;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(base: &Path, n: u32, kind: &str, milli: i64) -> PathBuf {
        let dir = base.join(format!("thermal_zone{n}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("type"), format!("{kind}\n")).unwrap();
        fs::write(dir.join("temp"), format!("{milli}\n")).unwrap();
        dir
    }

    fn cdev(base: &Path, n: u32, kind: &str, state: i64) -> PathBuf {
        let dir = base.join(format!("cooling_device{n}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("type"), format!("{kind}\n")).unwrap();
        fs::write(dir.join("cur_state"), format!("{state}\n")).unwrap();
        dir
    }

    fn link_cdev(zone: &Path, idx: u32, cdev_dir: &Path, trip: u32, trip_type: &str) {
        fs::write(zone.join(format!("trip_point_{trip}_type")), format!("{trip_type}\n")).unwrap();
        fs::write(zone.join(format!("cdev{idx}_trip_point")), format!("{trip}\n")).unwrap();
        std::os::unix::fs::symlink(cdev_dir, zone.join(format!("cdev{idx}"))).unwrap();
    }

    fn bcl(hwmon_base: &Path, n: u32, compatible: &str, alarm: i64) -> PathBuf {
        let dir = hwmon_base.join(format!("hwmon{n}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("uevent"), format!("OF_COMPATIBLE_0={compatible}\n")).unwrap();
        let path = dir.join("in0_min_alarm");
        fs::write(&path, format!("{alarm}\n")).unwrap();
        path
    }

    #[test]
    fn gates_on_os_throttling_raises_temp_ceiling_and_reacts_to_bcl_alarms() {
        let root = std::env::temp_dir().join(format!("fc-thermal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let tbase = root.join("thermal");
        let hbase = root.join("hwmon");
        let cpu_zone = zone(&tbase, 0, "cpu7-middle-thermal", 81_000);
        let gpu_zone = zone(&tbase, 1, "gpuss-0-thermal", 70_000);
        let vid_zone = zone(&tbase, 2, "video-thermal", 72_000);
        zone(&tbase, 3, "battery", 99_000);
        zone(&tbase, 4, "pm8550-thermal", 120_000);

        let fan_dir = cdev(&tbase, 0, "pwm-fan", 5);
        let cpufreq_dir = cdev(&tbase, 1, "cpufreq-cpu4", 0);
        let devfreq_dir = cdev(&tbase, 2, "thermal-devfreq-0", 0);
        let passive_dir = cdev(&tbase, 3, "soc-mitigation", 0);
        let active_dir = cdev(&tbase, 4, "active-cooler", 3);
        link_cdev(&cpu_zone, 0, &fan_dir, 0, "passive");
        link_cdev(&gpu_zone, 0, &passive_dir, 1, "passive");
        link_cdev(&gpu_zone, 1, &active_dir, 2, "active");

        let alarm_path = bcl(&hbase, 1, "qcom,pm8550-bcl", 0);
        let _ignored = bcl(&hbase, 2, "other,sensor", 1);

        let cpu = cpu_zone.join("temp");
        let vid = vid_zone.join("temp");
        let cpufreq = cpufreq_dir.join("cur_state");
        let devfreq = devfreq_dir.join("cur_state");
        let passive = passive_dir.join("cur_state");

        let mut backoff = Backoff::new(Thermal::find(&tbase, &hbase));
        let mut at = Instant::now();
        let mut step = |cpu_m: i64, vid_m: i64, c1: i64, c2: i64, c3: i64, alarm: i64| {
            fs::write(&cpu, cpu_m.to_string()).unwrap();
            fs::write(&vid, vid_m.to_string()).unwrap();
            fs::write(&cpufreq, c1.to_string()).unwrap();
            fs::write(&devfreq, c2.to_string()).unwrap();
            fs::write(&passive, c3.to_string()).unwrap();
            fs::write(&alarm_path, alarm.to_string()).unwrap();
            let change = backoff.check(at);
            at += CHECK_EVERY;
            change
        };

        assert_eq!(step(81_000, 72_000, 0, 0, 0, 0), None);
        assert_eq!(step(97_800, 72_000, 0, 0, 0, 0), None);
        assert_eq!(step(97_800, 72_000, 0, 0, 0, 0), None);

        assert_eq!(step(96_000, 72_000, 1, 0, 0, 0), None);
        assert_eq!(step(96_000, 72_000, 0, 0, 0, 0), None);

        assert_eq!(step(96_200, 72_000, 2, 0, 0, 0), None);
        assert_eq!(step(96_400, 72_000, 2, 0, 0, 0), Some(Change::Throttled(Some(96.4))));
        for _ in 0..(COOL_CHECKS - 1) {
            assert_eq!(step(96_000, 72_000, 0, 0, 0, 0), None);
        }
        assert_eq!(step(96_000, 72_000, 0, 0, 0, 0), Some(Change::Cooled(Some(96.0))));

        assert_eq!(step(92_000, 72_000, 0, 1, 0, 0), None);
        assert_eq!(step(92_500, 72_000, 0, 1, 0, 0), Some(Change::Throttled(Some(92.5))));
        assert_eq!(step(102_500, 72_000, 0, 0, 0, 0), None);
        for _ in 0..COOL_CHECKS {
            assert_eq!(step(97_000, 72_000, 0, 0, 0, 0), None);
        }
        for _ in 0..(COOL_CHECKS - 1) {
            assert_eq!(step(94_500, 72_000, 0, 0, 0, 0), None);
        }
        assert_eq!(step(94_500, 72_000, 0, 0, 0, 0), Some(Change::Cooled(Some(94.5))));

        assert_eq!(step(90_000, 72_000, 0, 0, 1, 0), None);
        assert_eq!(step(90_500, 72_000, 0, 0, 1, 0), Some(Change::Throttled(Some(90.5))));
        for _ in 0..(COOL_CHECKS - 1) {
            assert_eq!(step(90_000, 72_000, 0, 0, 0, 0), None);
        }
        assert_eq!(step(90_000, 72_000, 0, 0, 0, 0), Some(Change::Cooled(Some(90.0))));

        assert_eq!(step(102_000, 72_000, 0, 0, 0, 0), None);
        assert_eq!(step(102_400, 72_000, 0, 0, 0, 0), Some(Change::Hot(102.4)));
        assert_eq!(step(96_000, 72_000, 0, 0, 0, 0), None);
        for _ in 0..(COOL_CHECKS - 1) {
            assert_eq!(step(95_000, 72_000, 0, 0, 0, 0), None);
        }
        assert_eq!(step(95_000, 72_000, 0, 0, 0, 0), Some(Change::Cooled(Some(95.0))));

        assert_eq!(step(75_000, 72_000, 0, 0, 0, 1), Some(Change::PowerLimit));
        assert_eq!(step(75_000, 72_000, 0, 0, 0, 1), None);
        for _ in 0..(COOL_CHECKS - 1) {
            assert_eq!(step(75_000, 72_000, 0, 0, 0, 0), None);
        }
        assert_eq!(step(75_000, 72_000, 0, 0, 0, 0), Some(Change::Cooled(Some(75.0))));

        assert_eq!(step(75_000, 102_100, 0, 0, 0, 0), None);
        assert_eq!(step(75_000, 102_500, 0, 0, 0, 0), Some(Change::Hot(102.5)));

        fs::remove_dir_all(&root).unwrap();
    }
}
