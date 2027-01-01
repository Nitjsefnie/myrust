// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/pfs_instr_class.cc, pfs_server.cc (add_pfs_instr_to_array).

//! The instruments: what can be measured, and whether it is. Their names are those that a MySQL server registers.

use crate::memory::MemoryStat;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

/// `PFS_class_type`, in the order of `setup_instruments`
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ClassType {
    Mutex,
    Rwlock,
    Cond,
    File,
    Table,
    Stage,
    Statement,
    Transaction,
    Socket,
    Idle,
    Memory,
    Metadata,
    Error,
}

pub const CLASS_TYPES: usize = ClassType::Error as usize + 1;

impl ClassType {
    /// From the name: what stands before the part that is the instrument's own.
    fn of(name: &str) -> ClassType {
        use ClassType::*;
        let starts = [
            ("wait/synch/mutex/", Mutex),
            ("wait/synch/cond/", Cond),
            // `prlock`, `rwlock` and `sxlock`
            ("wait/synch/", Rwlock),
            ("wait/io/file/", File),
            ("wait/io/socket/", Socket),
            ("wait/io/table/", Table),
            ("wait/lock/table/", Table),
            ("wait/lock/metadata/", Metadata),
            ("stage/", Stage),
            ("statement/", Statement),
            ("transaction", Transaction),
            ("memory/", Memory),
            ("idle", Idle),
        ];
        let found = starts.iter().find(|(start, _)| name.starts_with(start));
        found.map_or(Error, |(_, class_type)| *class_type)
    }

    /// Whether an event of it is a wait
    pub fn is_wait(self) -> bool {
        use ClassType::*;
        matches!(self, Mutex | Rwlock | Cond | File | Table | Socket | Idle | Metadata)
    }
}

/// `PFS_instr_class`
#[derive(Debug)]
pub struct InstrClass {
    pub name: &'static str,
    pub class_type: ClassType,
    /// Its place among the instruments; the places of a type are side by side.
    pub index: u32,
    /// `false` for one that a component or plugin brings, until it has been installed once
    is_registered: AtomicBool,
    enabled: AtomicBool,
    timed: AtomicBool,
    /// Memory and errors have no time.
    pub can_be_timed: bool,
    pub properties: &'static str,
    /// `FLAGS` of memory: `None` where there are none.
    pub has_flags: bool,
    /// `controlled`: its memory counts for the limits of a connection.
    controlled: AtomicBool,
    pub volatility: u8,
    pub documentation: Option<&'static str>,
    /// Made when something is counted
    memory: OnceLock<Box<MemoryStat>>,
}

impl InstrClass {
    /// Where its memory is counted
    pub fn memory(&self) -> &MemoryStat {
        self.memory.get_or_init(Box::default)
    }
    /// The same, if anything was ever counted
    pub fn counted_memory(&self) -> Option<&MemoryStat> {
        self.memory.get().map(|stat| &**stat)
    }
    pub fn is_registered(&self) -> bool {
        self.is_registered.load(Relaxed)
    }
    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Relaxed)
    }
    #[inline]
    pub fn is_timed(&self) -> bool {
        self.timed.load(Relaxed)
    }
    pub fn is_controlled(&self) -> bool {
        self.controlled.load(Relaxed)
    }
    pub fn is_global(&self) -> bool {
        self.properties.contains("global_statistics")
    }
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Relaxed);
    }
    pub fn set_timed(&self, on: bool) {
        if self.can_be_timed {
            self.timed.store(on, Relaxed);
        }
    }
    /// Silently nothing for what is no memory of a thread
    pub fn set_controlled(&self, on: bool) {
        if self.has_flags && !self.is_global() {
            self.controlled.store(on, Relaxed);
        }
    }
}

/// `PFS_thread_class`
#[derive(Debug)]
pub struct ThreadClass {
    pub name: &'static str,
    enabled: AtomicBool,
    history: AtomicBool,
    pub properties: &'static str,
    pub volatility: u8,
    pub documentation: Option<&'static str>,
}

impl ThreadClass {
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Relaxed)
    }
    pub fn has_history(&self) -> bool {
        self.history.load(Relaxed)
    }
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Relaxed);
    }
    pub fn set_history(&self, on: bool) {
        self.history.store(on, Relaxed);
    }
    /// Its threads are connections.
    pub fn is_user(&self) -> bool {
        self.properties.contains("user")
    }
}

/// The names of `OTELLogLevel`, the values of `setup_loggers.LEVEL`
pub const LOG_LEVELS: [&str; 5] = ["none", "error", "warn", "info", "debug"];

/// `PFS_logger_class`
#[derive(Debug)]
pub struct LoggerClass {
    pub name: &'static str,
    /// An index of `LOG_LEVELS`
    pub level: AtomicU32,
    pub description: &'static str,
}

/// `PFS_meter_class`
#[derive(Debug)]
pub struct MeterClass {
    pub name: &'static str,
    pub frequency: AtomicU32,
    pub enabled: AtomicBool,
    pub description: &'static str,
}

/// `PFS_metric_class`
#[derive(Debug)]
pub struct MetricClass {
    pub name: &'static str,
    pub meter: &'static str,
    pub metric_type: &'static str,
    pub num_type: &'static str,
    pub unit: &'static str,
    pub description: &'static str,
}

/// How many instruments of a type there may be, and what the options say of them.
#[derive(Debug, Default)]
pub struct ClassConfig {
    /// `performance_schema = OFF`: there is nothing.
    pub is_off: bool,
    /// By `ClassType`
    pub max: [Option<usize>; CLASS_TYPES],
    pub max_thread: Option<usize>,
    pub max_logger: Option<usize>,
    pub max_meter: Option<usize>,
    pub max_metric: Option<usize>,
    /// `--performance-schema-instrument`: a pattern, whether it is enabled and timed
    pub instruments: Vec<(String, bool, bool)>,
}

/// All that there is, and how many found no place.
#[derive(Debug)]
pub struct Classes {
    pub instruments: Vec<InstrClass>,
    pub threads: Vec<ThreadClass>,
    pub loggers: Vec<LoggerClass>,
    pub meters: Vec<MeterClass>,
    pub metrics: Vec<MetricClass>,
    pub lost: [usize; CLASS_TYPES],
    pub threads_lost: usize,
    pub loggers_lost: usize,
    pub meters_lost: usize,
    pub metrics_lost: usize,
    /// Where the instruments of a type begin and end
    ranges: [(u32, u32); CLASS_TYPES],
    by_name: HashMap<&'static str, u32>,
}

static CONFIG: Mutex<Option<ClassConfig>> = Mutex::new(None);
static CLASSES: OnceLock<Classes> = OnceLock::new();

/// Before anything asks for an instrument: what the options say.
pub fn configure(config: ClassConfig) {
    *CONFIG.lock() = Some(config);
}

/// The value of `--performance-schema-instrument='NAME=VALUE'`: enabled, timed. `None`: there is no such value.
pub fn instrument_value(value: &str) -> Option<(bool, bool)> {
    match &value.to_ascii_lowercase()[..] {
        "counted" => Some((true, false)),
        "true" | "on" | "1" | "yes" => Some((true, true)),
        "false" | "off" | "0" | "no" => Some((false, false)),
        _ => None,
    }
}

/// A name against a pattern with `%` and `?`
fn is_like(name: &[u8], pattern: &[u8]) -> bool {
    match (name, pattern) {
        ([], []) => true,
        (_, [b'%', rest @ ..]) => (0..=name.len()).any(|i| is_like(&name[i..], rest)),
        ([_, name @ ..], [b'?', rest @ ..]) => is_like(name, rest),
        ([a, name @ ..], [b, rest @ ..]) => a.eq_ignore_ascii_case(b) && is_like(name, rest),
        _ => false,
    }
}

fn columns<const N: usize>(line: &'static str) -> [Option<&'static str>; N] {
    let mut columns = [None; N];
    for (column, text) in columns.iter_mut().zip(line.split('\t')) {
        *column = Some(text).filter(|&text| text != "\\N");
    }
    columns
}

fn take<T>(all: impl Iterator<Item = T>, max: Option<usize>) -> (Vec<T>, usize) {
    let mut all: Vec<T> = all.collect();
    let lost = all.len().saturating_sub(max.unwrap_or(usize::MAX));
    all.truncate(all.len() - lost);
    (all, lost)
}

fn load(config: &ClassConfig) -> Classes {
    let yes = |text: Option<&str>| text == Some("YES");
    let text = |text: Option<&'static str>| text.unwrap_or_default();
    let lines = |file: &'static str| if config.is_off { "" } else { file }.lines();
    let (mut lost, mut builtins) = ([0; CLASS_TYPES], 0);
    let mut ranges = [(0, 0); CLASS_TYPES];
    let mut instruments: Vec<InstrClass> = Vec::new();
    for line in lines(include_str!("instruments.tsv")) {
        let [
            name,
            enabled,
            timed,
            properties,
            flags,
            volatility,
            documentation,
            loadable,
        ] = columns(line);
        let name = text(name);
        let class_type = ClassType::of(name);
        let range = &mut ranges[class_type as usize];
        let index = instruments.len() as u32;
        if range.1 == 0 {
            *range = (index, index);
        }
        // Those of the performance schema itself have a place of their own.
        let builtin = name.starts_with("memory/performance_schema/");
        builtins += usize::from(builtin);
        let counted = (range.1 - range.0) as usize;
        let counted = if builtin {
            0
        } else if class_type == ClassType::Memory {
            counted - builtins
        } else {
            counted
        };
        if config.max[class_type as usize].is_some_and(|max| counted >= max) {
            lost[class_type as usize] += 1;
            continue;
        }
        range.1 = index + 1;
        let (mut enabled, mut is_timed) = (yes(enabled), yes(timed));
        // The longest pattern wins, and the last of these.
        let mut match_length = 0;
        for (pattern, is_enabled, timed) in &config.instruments {
            if pattern.len() >= match_length && is_like(name.as_bytes(), pattern.as_bytes()) {
                (enabled, is_timed, match_length) = (*is_enabled, *timed, pattern.len());
            }
        }
        instruments.push(InstrClass {
            name,
            class_type,
            index,
            is_registered: loadable.is_none().into(),
            enabled: enabled.into(),
            timed: (is_timed && timed.is_some()).into(),
            can_be_timed: timed.is_some(),
            properties: text(properties),
            has_flags: class_type == ClassType::Memory,
            controlled: text(flags).contains("controlled").into(),
            volatility: text(volatility).parse().unwrap_or(0),
            documentation,
            memory: OnceLock::new(),
        });
    }
    let threads = lines(include_str!("threads.tsv")).map(|line| {
        let [name, enabled, history, properties, volatility, documentation] = columns(line);
        ThreadClass {
            name: text(name),
            enabled: yes(enabled).into(),
            history: yes(history).into(),
            properties: text(properties),
            volatility: text(volatility).parse().unwrap_or(0),
            documentation,
        }
    });
    let loggers = lines(include_str!("loggers.tsv")).map(|line| {
        let [name, level, description] = columns(line);
        let level = LOG_LEVELS.iter().position(|&l| Some(l) == level).unwrap_or(0);
        LoggerClass {
            name: text(name),
            level: (level as u32).into(),
            description: text(description),
        }
    });
    let meters = lines(include_str!("meters.tsv")).map(|line| {
        let [name, frequency, enabled, description] = columns(line);
        MeterClass {
            name: text(name),
            frequency: text(frequency).parse().unwrap_or(0).into(),
            enabled: yes(enabled).into(),
            description: text(description),
        }
    });
    let metrics = lines(include_str!("metrics.tsv")).map(|line| {
        let [name, meter, metric_type, num_type, unit, description] = columns(line).map(text);
        MetricClass {
            name,
            meter,
            metric_type,
            num_type,
            unit,
            description,
        }
    });
    let (threads, threads_lost) = take(threads, config.max_thread);
    let (loggers, loggers_lost) = take(loggers, config.max_logger);
    let (meters, meters_lost) = take(meters, config.max_meter);
    let (metrics, metrics_lost) = take(metrics, config.max_metric);
    Classes {
        by_name: instruments.iter().map(|class| (class.name, class.index)).collect(),
        instruments,
        threads,
        loggers,
        meters,
        metrics,
        lost,
        threads_lost,
        loggers_lost,
        meters_lost,
        metrics_lost,
        ranges,
    }
}

pub fn classes() -> &'static Classes {
    CLASSES.get_or_init(|| load(&CONFIG.lock().take().unwrap_or_default()))
}

impl Classes {
    pub fn of_type(&self, class_type: ClassType) -> &[InstrClass] {
        let (first, end) = self.ranges[class_type as usize];
        &self.instruments[first as usize..end as usize]
    }

    /// `None`: it found no place, or the performance schema is off.
    pub fn find(&self, name: &str) -> Option<&InstrClass> {
        self.by_name.get(name).map(|&i| &self.instruments[i as usize])
    }

    /// `mysql_mutex_register` and its like, for what an installed component brings. Nobody takes it away again.
    pub fn register(&self, names: &[&str]) {
        let found = names.iter().filter_map(|name| self.find(name));
        found.for_each(|class| class.is_registered.store(true, Relaxed));
    }

    /// Those that are there, in their order
    pub fn registered(&self) -> impl Iterator<Item = &InstrClass> {
        self.instruments.iter().filter(|class| class.is_registered())
    }

    pub fn find_thread(&self, name: &str) -> Option<&ThreadClass> {
        self.threads.iter().find(|class| class.name == name)
    }
}

/// `PSI_…_key`: an instrument in the code that it measures. It is looked for once.
pub struct Key {
    name: &'static str,
    class: OnceLock<Option<&'static InstrClass>>,
}

impl Key {
    pub const fn new(name: &'static str) -> Key {
        Key {
            name,
            class: OnceLock::new(),
        }
    }

    #[inline]
    pub fn class(&self) -> Option<&'static InstrClass> {
        *self.class.get_or_init(|| classes().find(self.name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_choose_instruments() {
        let mut config = ClassConfig::default();
        for option in [
            "wait/synch/%=counted",
            "wait/synch/mutex/sql/LOCK_open=ON",
            "%=OFF",
            "statement/%=ON",
        ] {
            let (pattern, value) = option.split_once('=').expect("a pattern and a value");
            let (enabled, timed) = instrument_value(value).expect("a known value");
            config.instruments.push((pattern.into(), enabled, timed));
        }
        config.max[ClassType::File as usize] = Some(1);
        config.max[ClassType::Socket as usize] = Some(0);
        let all = load(&config);
        let state = |name| all.find(name).map(|class| (class.is_enabled(), class.is_timed()));
        assert_eq!(state("wait/synch/mutex/sql/LOCK_open"), Some((true, true)));
        assert_eq!(state("wait/synch/mutex/sql/LOCK_plugin"), Some((true, false)));
        assert_eq!(state("statement/sql/select"), Some((true, true)));
        assert_eq!(state("idle"), Some((false, false)));
        assert_eq!(all.of_type(ClassType::File).len(), 1);
        assert_eq!(all.of_type(ClassType::Socket).len(), 0);
        assert_eq!(all.lost[ClassType::Socket as usize], 7);
        let places = all.instruments.iter().enumerate();
        assert!(places.into_iter().all(|(i, class)| class.index as usize == i));
        assert!(
            all.of_type(ClassType::Statement)
                .iter()
                .all(|c| c.name.starts_with("statement/"))
        );
    }
}
