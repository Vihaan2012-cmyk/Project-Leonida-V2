//! What the sampling profiler (`LEONIDA_PROFILE`) does with the samples it takes: sorting an address into a
//! location, counting per thread and per location, and the text of `profile.txt`. Nothing here touches the
//! process, so it is tested without a game.

use std::collections::HashMap;
use std::fmt::Write as _;

/// Image and executable addresses are counted in buckets of this many bytes where no symbol is known.
pub const BUCKET: usize = 16;
const TOP_OVERALL: usize = 40;
const TOP_PER_THREAD: usize = 15;
const BUSY_THREADS: usize = 12;
const MAX_NAME: usize = 160;

/// Where a sampled address lies.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Loc {
    /// The title's image: the offset, rounded down to a bucket.
    Image(u32),
    /// Leonida's own executable: an index into the symbol names.
    Symbol(u32),
    /// Another module: its index in the module names and the offset in it.
    Module(u16, u32),
    /// A function that only waits: an index into the wait names.
    Wait(u8),
    /// Anywhere else, rounded down to a bucket.
    Other(usize),
}

/// The names that locations refer to.
#[derive(Default)]
pub struct Names {
    modules: Vec<String>,
    symbols: Vec<String>,
    symbol_index: HashMap<String, u32>,
    waits: Vec<String>,
}

impl Names {
    fn module(&mut self, name: &str) -> u16 {
        let found = self.modules.iter().position(|m| m == name);
        found.unwrap_or_else(|| {
            self.modules.push(name.to_string());
            self.modules.len() - 1
        }) as u16
    }

    fn symbol(&mut self, name: String) -> u32 {
        if let Some(index) = self.symbol_index.get(&name) {
            return *index;
        }
        let index = self.symbols.len() as u32;
        self.symbol_index.insert(name.clone(), index);
        self.symbols.push(name);
        index
    }

    pub fn show(&self, loc: Loc) -> String {
        let text = |list: &Vec<String>, index: usize| list.get(index).cloned().unwrap_or_default();
        match loc {
            Loc::Image(offset) => format!("image+{offset:#x}"),
            Loc::Symbol(index) => text(&self.symbols, index as usize),
            Loc::Module(module, offset) => {
                format!("{}!{offset:#x}", text(&self.modules, module as usize))
            }
            Loc::Wait(index) => text(&self.waits, index as usize),
            Loc::Other(address) => format!("{address:#x}"),
        }
    }
}

struct Range {
    base: usize,
    size: usize,
    name: u16,
}

/// Sorts addresses into locations. Symbols for the executable come from the closure given to `classify`, called once
/// per distinct address.
#[derive(Default)]
pub struct Classifier {
    image: (usize, usize),
    exe: (usize, usize),
    modules: Vec<Range>,
    /// Address ranges of the functions that only wait, with their index in the wait names.
    pub waits: Vec<(usize, usize, u8)>,
    pub names: Names,
    exe_cache: HashMap<usize, u32>,
}

impl Classifier {
    pub fn set_image(&mut self, base: usize, size: usize) {
        self.image = (base, size);
    }

    pub fn set_exe(&mut self, base: usize, size: usize) {
        self.exe = (base, size);
        self.exe_cache.clear();
    }

    /// Replaces the other modules' ranges: `(base, size, name)`.
    pub fn set_modules(&mut self, modules: &[(usize, usize, String)]) {
        let mut ranges = Vec::new();
        for (base, size, name) in modules {
            let name = self.names.module(name);
            ranges.push(Range {
                base: *base,
                size: *size,
                name,
            });
        }
        self.modules = ranges;
    }

    /// Declares a function that only waits: `length` bytes from `start`.
    pub fn add_wait(&mut self, name: &str, start: usize, length: usize) {
        if start == 0 || self.waits.iter().any(|w| w.0 == start) {
            return;
        }
        self.names.waits.push(name.to_string());
        self.waits
            .push((start, start + length, (self.names.waits.len() - 1) as u8));
    }

    pub fn classify(
        &mut self,
        address: usize,
        symbol: &mut dyn FnMut(usize) -> Option<String>,
    ) -> Loc {
        if let Some(w) = self.waits.iter().find(|w| (w.0..w.1).contains(&address)) {
            return Loc::Wait(w.2);
        }
        let (base, size) = self.image;
        if size != 0 && (base..base + size).contains(&address) {
            return Loc::Image(((address - base) & !(BUCKET - 1)) as u32);
        }
        let (base, size) = self.exe;
        if size != 0 && (base..base + size).contains(&address) {
            if let Some(index) = self.exe_cache.get(&address) {
                return Loc::Symbol(*index);
            }
            let name = symbol(address)
                .unwrap_or_else(|| format!("exe+{:#x}", (address - base) & !(BUCKET - 1)));
            let index = self.names.symbol(name);
            self.exe_cache.insert(address, index);
            return Loc::Symbol(index);
        }
        match self
            .modules
            .iter()
            .find(|m| (m.base..m.base + m.size).contains(&address))
        {
            Some(m) => Loc::Module(m.name, (address - m.base) as u32),
            None => Loc::Other(address & !(BUCKET - 1)),
        }
    }
}

/// Whether `address` lies in one of the wait functions' ranges.
pub fn is_wait(waits: &[(usize, usize, u8)], address: usize) -> bool {
    waits.iter().any(|w| (w.0..w.1).contains(&address))
}

#[derive(Default)]
pub struct ThreadStats {
    pub samples: u64,
    pub running: u64,
    /// Samples with a walked stack, which are the ones `inclusive` counts.
    pub walked: u64,
    pub own: HashMap<Loc, u64>,
    pub inclusive: HashMap<Loc, u64>,
    pub waiting: HashMap<Loc, u64>,
}

#[derive(Default)]
pub struct Profile {
    pub threads: HashMap<u32, ThreadStats>,
}

impl Profile {
    /// Counts one sample of `thread`: where its instruction pointer was and, when the stack was walked, the
    /// locations of its frames from the instruction pointer outward.
    pub fn record(&mut self, thread: u32, at: Loc, stack: &[Loc]) {
        let stats = self.threads.entry(thread).or_default();
        stats.samples += 1;
        if matches!(at, Loc::Wait(_)) {
            *stats.waiting.entry(at).or_default() += 1;
            return;
        }
        stats.running += 1;
        *stats.own.entry(at).or_default() += 1;
        if !stack.is_empty() {
            stats.walked += 1;
            for (i, loc) in stack.iter().enumerate() {
                if !stack[..i].contains(loc) {
                    *stats.inclusive.entry(*loc).or_default() += 1;
                }
            }
        }
    }

    pub fn samples(&self) -> u64 {
        self.threads.values().map(|t| t.samples).sum()
    }
}

fn top(
    own: &HashMap<Loc, u64>,
    inclusive: &HashMap<Loc, u64>,
    names: &Names,
    count: usize,
) -> Vec<(String, u64, u64)> {
    let mut merged: HashMap<String, (u64, u64)> = HashMap::new();
    for (loc, n) in own {
        merged.entry(names.show(*loc)).or_default().0 += n;
    }
    for (loc, n) in inclusive {
        merged.entry(names.show(*loc)).or_default().1 += n;
    }
    let mut rows: Vec<(String, u64, u64)> =
        merged.into_iter().map(|(k, v)| (k, v.0, v.1)).collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)).then(a.0.cmp(&b.0)));
    rows.truncate(count);
    rows
}

fn merge(into: &mut HashMap<Loc, u64>, from: &HashMap<Loc, u64>) {
    for (loc, n) in from {
        *into.entry(*loc).or_default() += n;
    }
}

fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 * 100.0 / whole as f64
    }
}

fn table(out: &mut String, rows: &[(String, u64, u64)]) {
    let _ = writeln!(out, "{:>8} {:>8}  location", "self", "incl");
    for (name, own, inclusive) in rows {
        let name: String = name.chars().take(MAX_NAME).collect();
        let _ = writeln!(out, "{own:>8} {inclusive:>8}  {name}");
    }
}

/// The text of `profile.txt`. `labels` name threads by id.
pub fn render(
    profile: &Profile,
    names: &Names,
    labels: &HashMap<u32, String>,
    elapsed_seconds: f64,
) -> String {
    let mut out = String::new();
    let total = profile.samples();
    let running: u64 = profile.threads.values().map(|t| t.running).sum();
    let walked: u64 = profile.threads.values().map(|t| t.walked).sum();
    let _ = writeln!(
        out,
        "profile after {elapsed_seconds:.1} s: {total} samples of {} threads, {running} of them running (not in a wait function)",
        profile.threads.len()
    );
    let _ = writeln!(
        out,
        "self counts every running sample; incl counts the {walked} samples whose stack was walked (every 4th, up to 8 frames), each location once per sample"
    );
    let _ = writeln!(
        out,
        "image+<offset> is an offset in the title's image rounded down to 16 bytes\n"
    );

    let mut own = HashMap::new();
    let mut inclusive = HashMap::new();
    for stats in profile.threads.values() {
        merge(&mut own, &stats.own);
        merge(&mut inclusive, &stats.inclusive);
    }
    let _ = writeln!(out, "== top {TOP_OVERALL} locations, all threads");
    table(&mut out, &top(&own, &inclusive, names, TOP_OVERALL));

    let mut order: Vec<(&u32, &ThreadStats)> = profile.threads.iter().collect();
    order.sort_by(|a, b| b.1.running.cmp(&a.1.running).then(a.0.cmp(b.0)));
    let label = |id: u32| labels.get(&id).cloned().unwrap_or_default();

    let _ = writeln!(out, "\n== threads, by running samples");
    let _ = writeln!(
        out,
        "{:>8} {:>8} {:>8}  thread",
        "samples", "running", "share"
    );
    for (id, stats) in &order {
        let _ = writeln!(
            out,
            "{:>8} {:>8} {:>7.1}%  {id} {}",
            stats.samples,
            stats.running,
            percent(stats.running, stats.samples),
            label(**id)
        );
    }

    for (id, stats) in order
        .iter()
        .filter(|(_, s)| s.running > 0)
        .take(BUSY_THREADS)
    {
        let _ = writeln!(
            out,
            "\n== thread {id} {}: {} samples, {:.1}% running",
            label(**id),
            stats.samples,
            percent(stats.running, stats.samples)
        );
        table(
            &mut out,
            &top(&stats.own, &stats.inclusive, names, TOP_PER_THREAD),
        );
        let mut waits: Vec<(String, u64)> = stats
            .waiting
            .iter()
            .map(|(loc, n)| (names.show(*loc), *n))
            .collect();
        waits.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        for (name, n) in waits.iter().take(3) {
            let _ = writeln!(out, "{n:>8} waiting in {name}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classifier() -> Classifier {
        let mut c = Classifier::default();
        c.set_image(0x1_4000_0000, 0x1000_0000);
        c.set_exe(0x7ff6_0000_0000, 0x10_0000);
        c.set_modules(&[(0x7ffa_0000_0000, 0x20_0000, "ntdll.dll".to_string())]);
        c.add_wait("ntdll!NtWaitForSingleObject", 0x7ffa_0000_1000, 0x18);
        c
    }

    fn no_symbol(_: usize) -> Option<String> {
        None
    }

    #[test]
    fn addresses_are_sorted_into_their_locations() {
        let mut c = classifier();
        assert_eq!(
            c.classify(0x1_4000_1234, &mut no_symbol),
            Loc::Image(0x1230)
        );
        assert_eq!(
            c.classify(0x7ffa_0000_1014, &mut no_symbol),
            Loc::Wait(0),
            "inside the wait stub"
        );
        assert_eq!(
            c.classify(0x7ffa_0000_1018, &mut no_symbol),
            Loc::Module(0, 0x1018),
            "just past it"
        );
        assert_eq!(
            c.classify(0x5000_0007, &mut no_symbol),
            Loc::Other(0x5000_0000)
        );
        let loc = c.classify(0x7ff6_0000_1237, &mut no_symbol);
        assert_eq!(c.names.show(loc), "exe+0x1230");
        assert_eq!(c.names.show(Loc::Module(0, 0x40)), "ntdll.dll!0x40");
        assert_eq!(c.names.show(Loc::Image(0x1230)), "image+0x1230");
    }

    #[test]
    fn executable_addresses_are_resolved_once_and_functions_share_a_location() {
        let mut c = classifier();
        let mut asked = Vec::new();
        let mut resolve = |a: usize| {
            asked.push(a);
            Some("shims::heap::alloc".to_string())
        };
        let a = c.classify(0x7ff6_0000_2000, &mut resolve);
        let b = c.classify(0x7ff6_0000_2000, &mut resolve);
        let other = c.classify(0x7ff6_0000_2040, &mut resolve);
        assert_eq!(a, b);
        assert_eq!(a, other, "two addresses in one function");
        assert_eq!(asked, vec![0x7ff6_0000_2000, 0x7ff6_0000_2040]);
        assert_eq!(c.names.show(a), "shims::heap::alloc");
    }

    #[test]
    fn running_samples_count_for_self_and_walked_stacks_once_per_location() {
        let mut p = Profile::default();
        let (a, b, w) = (Loc::Image(0x10), Loc::Image(0x20), Loc::Wait(0));
        p.record(1, a, &[]);
        p.record(1, a, &[a, b, a]);
        p.record(1, w, &[]);
        let t = &p.threads[&1];
        assert_eq!((t.samples, t.running, t.walked), (3, 2, 1));
        assert_eq!(t.own[&a], 2);
        assert_eq!(t.inclusive[&a], 1, "recursion counts once");
        assert_eq!(t.inclusive[&b], 1);
        assert_eq!(t.waiting[&w], 1);
        assert!(!t.own.contains_key(&w));
    }

    #[test]
    fn the_report_names_locations_and_threads_and_gives_each_threads_running_share() {
        let mut c = classifier();
        let mut p = Profile::default();
        let hot = c.classify(0x1_4000_0100, &mut no_symbol);
        let caller = c.classify(0x1_4000_0200, &mut no_symbol);
        let wait = c.classify(0x7ffa_0000_1014, &mut no_symbol);
        for _ in 0..3 {
            p.record(7, hot, &[hot, caller]);
        }
        p.record(7, wait, &[]);
        for _ in 0..2 {
            p.record(9, wait, &[]);
        }
        let labels = HashMap::from([(7, "render".to_string()), (9, "idle".to_string())]);
        let text = render(&p, &c.names, &labels, 12.34);
        assert!(
            text.starts_with("profile after 12.3 s: 6 samples of 2 threads, 3 of them running")
        );
        let line = |needle: &str| {
            text.lines()
                .find(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("no line with {needle} in\n{text}"))
        };
        assert!(line("image+0x100").trim_start().starts_with("3        3"));
        assert!(line("image+0x200").trim_start().starts_with("0        3"));
        assert!(line("7 render").contains("75.0%"));
        assert!(line("9 idle").contains("0.0%"));
        assert!(line("== thread 7 render").contains("4 samples, 75.0% running"));
        assert!(
            !text.contains("== thread 9"),
            "an idle thread has no detail"
        );
        assert!(line("waiting in").contains("1 waiting in ntdll!NtWaitForSingleObject"));
    }

    #[test]
    fn the_overall_list_is_cut_at_forty_and_a_thread_list_at_fifteen() {
        let mut p = Profile::default();
        for i in 0..60u32 {
            for _ in 0..=i {
                p.record(1, Loc::Image(i * 16), &[]);
            }
        }
        let text = render(&p, &Names::default(), &HashMap::new(), 1.0);
        let overall = text
            .split("== top 40")
            .nth(1)
            .and_then(|s| s.split("\n== threads").next())
            .unwrap_or_default();
        assert_eq!(overall.matches("image+").count(), 40);
        assert!(
            overall.contains("image+0x3b0"),
            "the most sampled comes first"
        );
        assert!(!overall.contains("image+0x0\n"), "the least sampled is cut");
        let detail = text.split("== thread 1").nth(1).unwrap_or_default();
        assert_eq!(detail.matches("image+").count(), 15);
    }
}
