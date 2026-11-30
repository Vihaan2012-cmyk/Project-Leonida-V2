//! `LEONIDA_TRACE_WAITS=1`: notes the long waits of the title's threads and what they waited on.
//!
//! The runtime's wait shims (`shims::waits`) report each finished wait here; the queue reports when a fence's
//! `Signal` was queued and when the worker ran it, and when a fence event was armed and set. A note for a long wait
//! then says whether the object was a fence event (and where the `Signal` it needed was held up: not queued yet,
//! queued behind a long submission, or the event set late) or an event the title signals itself (and when). Every ten
//! seconds a summary names the call sites that spent the most time waiting or sleeping. The value is the shortest wait
//! noted, in milliseconds (`1` means 100). Off, nothing is recorded.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::com;

const SIGNALS_KEPT: usize = 64;
const TABLE_LIMIT: usize = 8192;
const NOTE_LIMIT: u64 = 20_000;
const SUMMARY_EVERY: Duration = Duration::from_secs(10);
const SUMMARY_SITES: usize = 8;

fn setting() -> Option<u64> {
    static SETTING: OnceLock<Option<u64>> = OnceLock::new();
    *SETTING.get_or_init(|| {
        let text = std::env::var("LEONIDA_TRACE_WAITS").ok()?;
        let text = text.trim();
        match text.parse::<u64>() {
            Ok(0) => None,
            Ok(1) => Some(100),
            Ok(ms) => Some(ms),
            Err(_) => (!text.is_empty()).then_some(100),
        }
    })
}

/// Whether wait tracing is on.
pub fn enabled() -> bool {
    setting().is_some()
}

/// The shortest wait that is noted, in milliseconds.
pub fn threshold_ms() -> u64 {
    setting().unwrap_or(u64::MAX)
}

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// A time on the tracer's clock, started at the first call.
pub fn now() -> Duration {
    epoch().elapsed()
}

struct SignalLog {
    value: u64,
    queue: u32,
    queued: Duration,
    ran: Option<Duration>,
}

#[derive(Default)]
struct FenceLog {
    signals: VecDeque<SignalLog>,
}

struct Armed {
    fence: usize,
    value: u64,
    at: Duration,
    completed: u64,
    set: Option<Duration>,
}

#[derive(Default)]
struct Signalled {
    last: Option<Duration>,
    count: u64,
    site: Option<usize>,
}

#[derive(Default)]
struct SiteStat {
    waits: u64,
    total: Duration,
    longest: Duration,
    thread: String,
    last_handle: usize,
}

/// What a queue's worker spends its time on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Blocked for the next operation: the title has sent none.
    Idle,
    Execute,
    /// A fence wait queued on the queue (`Wait`).
    Fence,
    /// A call queued behind the lists, `PresentX`.
    Call,
}

#[derive(Default)]
struct QueueStat {
    idle: Duration,
    execute: Duration,
    fence: Duration,
    call: Duration,
    submissions: u64,
    lists: u64,
}

#[derive(Default)]
pub struct Tracker {
    queues: HashMap<u32, QueueStat>,
    fences: HashMap<usize, FenceLog>,
    armed: HashMap<usize, Armed>,
    signalled: HashMap<usize, Signalled>,
    sites: HashMap<(&'static str, usize), SiteStat>,
    last_summary: Duration,
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// `at` against the start of a wait: "-12.0 ms" before it, "+340.5 ms" after.
fn relative(at: Duration, start: Duration) -> String {
    if at >= start {
        format!("+{:.1} ms", ms(at - start))
    } else {
        format!("-{:.1} ms", ms(start - at))
    }
}

fn bound<K: std::hash::Hash + Eq, V>(map: &mut HashMap<K, V>) {
    if map.len() > TABLE_LIMIT {
        map.clear();
    }
}

/// One finished wait, as the shims see it.
pub struct Wait<'a> {
    pub kind: &'static str,
    pub handles: &'a [usize],
    pub timeout_ms: u32,
    pub start: Duration,
    pub end: Duration,
    pub result: u32,
    pub site: Option<usize>,
    pub thread: &'a str,
}

impl Tracker {
    pub fn signal_queued(&mut self, fence: usize, queue: u32, value: u64, now: Duration) {
        bound(&mut self.fences);
        let log = self.fences.entry(fence).or_default();
        if log.signals.len() == SIGNALS_KEPT {
            log.signals.pop_front();
        }
        log.signals.push_back(SignalLog {
            value,
            queue,
            queued: now,
            ran: None,
        });
    }

    /// The worker ran a `Signal`; a line when it ran `threshold` or more after the title queued it.
    pub fn signal_ran(
        &mut self,
        fence: usize,
        value: u64,
        now: Duration,
        threshold: Duration,
    ) -> Option<String> {
        let log = self.fences.get_mut(&fence)?;
        let signal = log
            .signals
            .iter_mut()
            .rev()
            .find(|s| s.value == value && s.ran.is_none())?;
        signal.ran = Some(now);
        let held = now.saturating_sub(signal.queued);
        (held >= threshold).then(|| {
            format!(
                "fence {fence:#x} signalled late: Signal({value}) on queue {} ran {:.1} ms after the title queued it",
                signal.queue,
                ms(held)
            )
        })
    }

    pub fn event_armed(
        &mut self,
        handle: usize,
        fence: usize,
        value: u64,
        completed: u64,
        now: Duration,
    ) {
        bound(&mut self.armed);
        self.armed.insert(
            handle,
            Armed {
                fence,
                value,
                at: now,
                completed,
                set: None,
            },
        );
    }

    pub fn fence_event_set(&mut self, handle: usize, now: Duration) {
        if let Some(armed) = self.armed.get_mut(&handle) {
            armed.set = Some(now);
        }
    }

    pub fn event_signalled(&mut self, handle: usize, site: Option<usize>, now: Duration) {
        bound(&mut self.signalled);
        let entry = self.signalled.entry(handle).or_default();
        entry.last = Some(now);
        entry.count += 1;
        entry.site = site;
    }

    fn describe(&self, handle: usize, start: Duration) -> String {
        if let Some(armed) = self.armed.get(&handle) {
            let mut text = format!(
                "fence {:#x} for value {} (the fence was at {}), armed {}",
                armed.fence,
                armed.value,
                armed.completed,
                relative(armed.at, start)
            );
            let signal = self.fences.get(&armed.fence).and_then(|log| {
                log.signals
                    .iter()
                    .filter(|s| s.value >= armed.value)
                    .min_by_key(|s| s.value)
            });
            match signal {
                None => text.push_str("; no Signal for it queued yet"),
                Some(s) => {
                    text.push_str(&format!(
                        "; Signal({}) on queue {} queued {}",
                        s.value,
                        s.queue,
                        relative(s.queued, start)
                    ));
                    match s.ran {
                        Some(ran) => {
                            text.push_str(&format!(", run by the worker {}", relative(ran, start)))
                        }
                        None => text.push_str(", not run by the worker yet"),
                    }
                }
            }
            match armed.set {
                Some(set) => text.push_str(&format!("; event set {}", relative(set, start))),
                None => text.push_str("; event not set yet"),
            }
            return text;
        }
        if let Some(entry) = self.signalled.get(&handle) {
            let last = entry.last.map_or("never".into(), |t| relative(t, start));
            let site = entry
                .site
                .map_or(String::new(), |s| format!(" from image offset {s:#x}"));
            return format!(
                "an object the title signals itself, set or released {} times, last {last}{site}",
                entry.count
            );
        }
        "an object nobody signalled through SetEvent or ReleaseSemaphore (a thread, a timer, a file, or signalled by the runtime)".into()
    }

    /// Takes one finished wait; returns the notes to write.
    pub fn finished(&mut self, wait: &Wait<'_>, threshold: Duration) -> Vec<String> {
        let elapsed = wait.end.saturating_sub(wait.start);
        let mut out = Vec::new();
        let stat = self
            .sites
            .entry((wait.kind, wait.site.unwrap_or(0)))
            .or_default();
        stat.waits += 1;
        stat.total += elapsed;
        stat.longest = stat.longest.max(elapsed);
        if stat.thread.is_empty() {
            stat.thread = wait.thread.to_string();
        }
        stat.last_handle = wait.handles.first().copied().unwrap_or(0);
        if elapsed >= threshold && wait.kind != "Sleep" {
            let what: Vec<String> = wait
                .handles
                .iter()
                .take(4)
                .map(|h| format!("handle {h:#x}: {}", self.describe(*h, wait.start)))
                .collect();
            let more = wait.handles.len().saturating_sub(4);
            let timeout = if wait.timeout_ms == u32::MAX {
                "no timeout".to_string()
            } else {
                format!("timeout {} ms", wait.timeout_ms)
            };
            out.push(format!(
                "title wait: thread '{}' waited {:.1} ms in {} ({timeout}, result {:#x}) from image offset {}; {}{}",
                wait.thread,
                ms(elapsed),
                wait.kind,
                wait.result,
                wait.site.map_or("?".into(), |s| format!("{s:#x}")),
                what.join("; "),
                if more > 0 { format!("; and {more} more") } else { String::new() },
            ));
        }
        out.extend(self.summaries(wait.end));
        out
    }

    /// Adds `time` to what a queue's worker spent in `phase`; `lists` counts those a submission took.
    pub fn queue_time(
        &mut self,
        queue: u32,
        phase: Phase,
        time: Duration,
        lists: usize,
        now: Duration,
    ) -> Vec<String> {
        let stat = self.queues.entry(queue).or_default();
        match phase {
            Phase::Idle => stat.idle += time,
            Phase::Execute => {
                stat.execute += time;
                stat.submissions += 1;
                stat.lists += lists as u64;
            }
            Phase::Fence => stat.fence += time,
            Phase::Call => stat.call += time,
        }
        self.summaries(now)
    }

    /// The summary lines, when ten seconds have passed since the last ones.
    fn summaries(&mut self, now: Duration) -> Vec<String> {
        if now.saturating_sub(self.last_summary) < SUMMARY_EVERY {
            return Vec::new();
        }
        self.last_summary = now;
        let mut out = Vec::new();
        out.extend(self.summary());
        let mut queues: Vec<_> = self.queues.drain().collect();
        queues.sort_by_key(|(id, _)| *id);
        let busy: Vec<String> = queues
            .iter()
            .filter(|(_, q)| q.idle + q.execute + q.fence + q.call >= Duration::from_millis(100))
            .map(|(id, q)| {
                format!(
                    "queue {id}: waiting for the title {:.0} ms, in Execute {:.0} ms ({} submissions, {} lists), on fences {:.0} ms, in queued calls {:.0} ms",
                    ms(q.idle),
                    ms(q.execute),
                    q.submissions,
                    q.lists,
                    ms(q.fence),
                    ms(q.call)
                )
            })
            .collect();
        if !busy.is_empty() {
            out.push(format!(
                "queue workers since the last summary: {}",
                busy.join("; ")
            ));
        }
        out
    }

    fn summary(&mut self) -> Option<String> {
        let mut sites: Vec<_> = self
            .sites
            .iter()
            .filter(|(_, s)| !s.total.is_zero())
            .collect();
        if sites.is_empty() {
            return None;
        }
        sites.sort_by_key(|(_, s)| std::cmp::Reverse(s.total));
        let list: Vec<String> = sites
            .iter()
            .take(SUMMARY_SITES)
            .map(|((kind, site), s)| {
                format!(
                    "{kind} at image offset {site:#x} on '{}': {} waits, {:.0} ms in all, longest {:.0} ms, last on {:#x}",
                    s.thread,
                    s.waits,
                    ms(s.total),
                    ms(s.longest),
                    s.last_handle
                )
            })
            .collect();
        let text = format!("title waits since the last summary: {}", list.join("; "));
        self.sites.clear();
        Some(text)
    }
}

static TRACKER: Mutex<Option<Tracker>> = Mutex::new(None);
static NOTED: AtomicU64 = AtomicU64::new(0);

fn with<R>(f: impl FnOnce(&mut Tracker) -> R) -> Option<R> {
    if !enabled() {
        return None;
    }
    let mut guard = TRACKER.lock().unwrap_or_else(|e| e.into_inner());
    Some(f(guard.get_or_insert_with(Tracker::default)))
}

fn write(lines: Vec<String>) {
    for line in lines {
        if NOTED.fetch_add(1, Ordering::Relaxed) < NOTE_LIMIT {
            com::note(line);
        }
    }
}

/// `Signal(fence, value)` was called on a queue.
pub fn signal_queued(fence: usize, queue: u32, value: u64) {
    with(|t| t.signal_queued(fence, queue, value, now()));
}

/// A queue's worker ran the `Signal`.
pub fn signal_ran(fence: usize, value: u64) {
    let threshold = Duration::from_millis(threshold_ms());
    if let Some(Some(line)) = with(|t| t.signal_ran(fence, value, now(), threshold)) {
        write(vec![line]);
    }
}

/// `SetEventOnCompletion` armed `handle` for `value`.
pub fn event_armed(handle: usize, fence: usize, value: u64, completed: u64) {
    with(|t| t.event_armed(handle, fence, value, completed, now()));
}

/// The fence reached the value and the runtime set the event.
pub fn fence_event_set(handle: usize) {
    with(|t| t.fence_event_set(handle, now()));
}

/// The title asked for a fence's completed-value address, which it polls (with `Sleep(1)` between looks, or spinning).
/// Noted for the first few fences, so the long `Sleep` sites in the summary can be tied to fences.
pub fn cell_handed_out(fence: usize, cell: usize) {
    static NOTED: AtomicU64 = AtomicU64::new(0);
    if enabled() && NOTED.fetch_add(1, Ordering::Relaxed) < 32 {
        com::note(format!(
            "the title polls fence {fence:#x} through its completed-value address {cell:#x}"
        ));
    }
}

/// The title set an event or released a semaphore.
pub fn event_signalled(handle: usize, site: Option<usize>) {
    with(|t| t.event_signalled(handle, site, now()));
}

/// A wait of a title thread ended.
pub fn finished(wait: &Wait<'_>) {
    let threshold = Duration::from_millis(threshold_ms());
    if let Some(lines) = with(|t| t.finished(wait, threshold)) {
        write(lines);
    }
}

/// A wait the runtime made on the title's behalf (frame events): noted when it was long.
pub fn runtime_wait(what: &str, start: Duration, detail: impl FnOnce() -> String) {
    if !enabled() {
        return;
    }
    let elapsed = now().saturating_sub(start);
    if elapsed >= Duration::from_millis(threshold_ms()) {
        write(vec![format!(
            "title wait: {what} blocked the calling thread for {:.1} ms; {}",
            ms(elapsed),
            detail()
        )]);
    }
}

/// A queue operation that took long: a submission that kept the queue's worker busy, or a GPU-side fence wait. Every
/// operation, and the time the worker spent waiting for the next one, also goes into the ten-second summary.
pub fn queue_op(
    queue: u32,
    phase: Phase,
    start: Duration,
    lists: usize,
    what: &str,
    detail: impl FnOnce() -> String,
) {
    if !enabled() {
        return;
    }
    let end = now();
    let elapsed = end.saturating_sub(start);
    if let Some(lines) = with(|t| t.queue_time(queue, phase, elapsed, lists, end)) {
        write(lines);
    }
    if phase != Phase::Idle && elapsed >= Duration::from_millis(threshold_ms()) {
        write(vec![format!(
            "queue wait: queue {queue} spent {:.1} ms in {what} ({}); operations behind it were held that long",
            ms(elapsed),
            detail()
        )]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn wait(handle: &[usize], start: u64, end: u64) -> Wait<'_> {
        Wait {
            kind: "WaitForSingleObject",
            handles: handle,
            timeout_ms: u32::MAX,
            start: d(start),
            end: d(end),
            result: 0,
            site: Some(0x1234),
            thread: "main",
        }
    }

    #[test]
    fn queue_time_is_summarised_every_ten_seconds() {
        let mut t = Tracker::default();
        assert!(
            t.queue_time(1, Phase::Idle, d(4_000), 0, d(4_000))
                .is_empty()
        );
        assert!(
            t.queue_time(1, Phase::Execute, d(900), 3, d(4_900))
                .is_empty()
        );
        assert!(t.queue_time(2, Phase::Call, d(50), 0, d(5_000)).is_empty());
        let lines = t.queue_time(1, Phase::Execute, d(1_100), 2, d(10_000));
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains(
                "queue 1: waiting for the title 4000 ms, in Execute 2000 ms (2 submissions, 5 lists)"
            ),
            "{}",
            lines[0]
        );
        assert!(!lines[0].contains("queue 2"), "{}", lines[0]);
        assert!(t.queue_time(1, Phase::Idle, d(10), 0, d(10_100)).is_empty());
    }

    #[test]
    fn a_short_wait_is_not_noted() {
        let mut t = Tracker::default();
        assert!(t.finished(&wait(&[8], 0, 50), d(100)).is_empty());
    }

    #[test]
    fn a_fence_wait_says_where_the_signal_was_held_up() {
        let mut t = Tracker::default();
        t.event_armed(0x40, 0xf0, 7, 6, d(10));
        t.signal_queued(0xf0, 2, 7, d(12));
        t.signal_ran(0xf0, 7, d(900), d(100));
        t.fence_event_set(0x40, d(900));
        let lines = t.finished(&wait(&[0x40], 20, 901), d(100));
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert!(line.contains("for value 7"), "{line}");
        assert!(
            line.contains("Signal(7) on queue 2 queued -8.0 ms"),
            "{line}"
        );
        assert!(line.contains("run by the worker +880.0 ms"), "{line}");
        assert!(line.contains("event set +880.0 ms"), "{line}");
    }

    #[test]
    fn a_signal_run_late_is_reported_and_a_prompt_one_is_not() {
        let mut t = Tracker::default();
        t.signal_queued(0xf0, 3, 4, d(10));
        t.signal_queued(0xf0, 3, 5, d(10));
        let late = t.signal_ran(0xf0, 4, d(450), d(100)).unwrap();
        assert!(
            late.contains("Signal(4) on queue 3 ran 440.0 ms after"),
            "{late}"
        );
        assert_eq!(t.signal_ran(0xf0, 5, d(50), d(100)), None);
        assert_eq!(t.signal_ran(0xf0, 5, d(900), d(100)), None);
    }

    #[test]
    fn a_fence_value_nobody_signalled_is_named() {
        let mut t = Tracker::default();
        t.event_armed(0x40, 0xf0, 9, 6, d(10));
        t.signal_queued(0xf0, 2, 7, d(12));
        let lines = t.finished(&wait(&[0x40], 20, 500), d(100));
        assert!(
            lines[0].contains("no Signal for it queued yet"),
            "{}",
            lines[0]
        );
        assert!(lines[0].contains("event not set yet"), "{}", lines[0]);
    }

    #[test]
    fn a_later_signal_covers_an_earlier_value() {
        let mut t = Tracker::default();
        t.event_armed(0x40, 0xf0, 5, 4, d(1));
        t.signal_queued(0xf0, 1, 8, d(2));
        let lines = t.finished(&wait(&[0x40], 3, 400), d(100));
        assert!(lines[0].contains("Signal(8)"), "{}", lines[0]);
    }

    #[test]
    fn an_event_the_title_sets_shows_when() {
        let mut t = Tracker::default();
        t.event_signalled(0x50, Some(0x99), d(300));
        t.event_signalled(0x50, Some(0x98), d(700));
        let lines = t.finished(&wait(&[0x50], 100, 701), d(100));
        assert!(
            lines[0].contains("set or released 2 times, last +600.0 ms from image offset 0x98"),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn an_unknown_handle_is_said_to_be_unknown() {
        let mut t = Tracker::default();
        let lines = t.finished(&wait(&[0x60], 0, 300), d(100));
        assert!(
            lines[0].contains("nobody signalled through SetEvent"),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn the_summary_ranks_sites_by_time_and_resets() {
        let mut t = Tracker::default();
        let sleep = |site, start, end| Wait {
            kind: "Sleep",
            handles: &[],
            timeout_ms: 1,
            start: d(start),
            end: d(end),
            result: 0,
            site: Some(site),
            thread: "main",
        };
        assert!(t.finished(&sleep(0x10, 0, 2), d(100)).is_empty());
        assert!(t.finished(&sleep(0x20, 2, 12), d(100)).is_empty());
        let lines = t.finished(&sleep(0x20, 12_000, 12_010), d(100));
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert!(
            line.find("0x20").unwrap() < line.find("0x10").unwrap(),
            "{line}"
        );
        assert!(line.contains("2 waits, 20 ms in all"), "{line}");
        assert!(t.sites.is_empty());
    }

    #[test]
    fn long_sleeps_are_counted_but_not_noted_one_by_one() {
        let mut t = Tracker::default();
        let w = Wait {
            kind: "Sleep",
            handles: &[],
            timeout_ms: 500,
            start: d(0),
            end: d(500),
            result: 0,
            site: None,
            thread: "x",
        };
        assert!(t.finished(&w, d(100)).is_empty());
    }
}
