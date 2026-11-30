//! `LEONIDA_GPU_PROFILE=<seconds>`: from the first submission that many seconds after the first one, the GPU
//! writes a timestamp around each draw, dispatch, copy and clear of the next `SUBMISSIONS` submissions, and the
//! time is noted by what did it (the pipeline key of a draw or dispatch, else the kind of command), largest first.
//! For finding where a frame's GPU time goes.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use ash::vk;

const SUBMISSIONS: u32 = 60;
const QUERIES: u32 = 16_384;

static ARMED: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<Option<State>> = Mutex::new(None);

struct State {
    pool: vk::QueryPool,
    period_ns: f64,
    next: u32,
    labels: Vec<String>,
    started: Instant,
    profiled: u32,
    totals: HashMap<String, (u32, f64)>,
    /// Indirect mesh dispatches by pipeline: calls, the most groups a record asked for, groups in all.
    mesh_groups: HashMap<String, (u32, u64, u64)>,
    done: bool,
}

fn after() -> Option<f64> {
    static AFTER: std::sync::OnceLock<Option<f64>> = std::sync::OnceLock::new();
    *AFTER.get_or_init(|| {
        std::env::var("LEONIDA_GPU_PROFILE")
            .ok()
            .and_then(|v| v.trim().parse().ok())
    })
}

/// Whether this submission's commands are being timed.
pub fn armed() -> bool {
    ARMED.load(Ordering::Relaxed)
}

/// Call with the submission's first command buffer before anything is recorded into it: decides whether this
/// submission is timed and, if so, resets the queries.
pub fn start(
    device: &ash::Device,
    properties: &vk::PhysicalDeviceProperties,
    cb: vk::CommandBuffer,
) {
    let Some(after) = after() else {
        return;
    };
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.is_none() {
        let info = vk::QueryPoolCreateInfo::default()
            .query_type(vk::QueryType::TIMESTAMP)
            .query_count(QUERIES);
        // SAFETY: a pool of this device, destroyed never (it lives as long as the process).
        let Ok(pool) = (unsafe { device.create_query_pool(&info, None) }) else {
            return;
        };
        *state = Some(State {
            pool,
            period_ns: f64::from(properties.limits.timestamp_period),
            next: 0,
            labels: Vec::new(),
            started: Instant::now(),
            profiled: 0,
            totals: HashMap::new(),
            mesh_groups: HashMap::new(),
            done: false,
        });
    }
    let s = state.as_mut().expect("made above");
    if s.done || s.started.elapsed().as_secs_f64() < after {
        return;
    }
    // SAFETY: `cb` is recording and outside a rendering scope.
    unsafe { device.cmd_reset_query_pool(cb, s.pool, 0, QUERIES) };
    s.next = 0;
    s.labels.clear();
    ARMED.store(true, Ordering::Relaxed);
}

/// A timestamp before a command; `None` when not timing or out of queries.
pub fn begin(
    device: &ash::Device,
    cb: vk::CommandBuffer,
    label: impl FnOnce() -> String,
) -> Option<u32> {
    if !armed() {
        return None;
    }
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let s = state.as_mut()?;
    if s.next + 2 > QUERIES {
        return None;
    }
    let at = s.next;
    s.next += 2;
    s.labels.push(label());
    // SAFETY: the query was reset at the start of this submission.
    unsafe { device.cmd_write_timestamp(cb, vk::PipelineStageFlags::TOP_OF_PIPE, s.pool, at) };
    Some(at)
}

/// The timestamp after the command `begin` returned `at` for.
pub fn end(device: &ash::Device, cb: vk::CommandBuffer, at: Option<u32>) {
    let Some(at) = at else {
        return;
    };
    let state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = state.as_ref() {
        // SAFETY: as in `begin`.
        unsafe {
            device.cmd_write_timestamp(cb, vk::PipelineStageFlags::BOTTOM_OF_PIPE, s.pool, at + 1)
        };
    }
}

/// Call after the timed submission finished on the GPU: adds its times up, and notes them once enough
/// submissions were timed.
pub fn finish(device: &ash::Device, gpu_ms: f64) {
    if !ARMED.swap(false, Ordering::Relaxed) {
        return;
    }
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = state.as_mut() else {
        return;
    };
    let count = s.next as usize;
    let mut stamps = vec![0u64; count];
    if count > 0 {
        // SAFETY: the queries `0..count` were written by the finished submission.
        let read = unsafe {
            device.get_query_pool_results(
                s.pool,
                0,
                &mut stamps,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
            )
        };
        if read.is_err() {
            return;
        }
    }
    let mut timed = 0.0;
    let mut calls = 0;
    for (i, label) in s.labels.drain(..).enumerate() {
        let (a, b) = (stamps[2 * i], stamps[2 * i + 1]);
        let ns = b.saturating_sub(a) as f64 * s.period_ns;
        let entry = s.totals.entry(label).or_insert((0, 0.0));
        entry.0 += 1;
        entry.1 += ns;
        timed += ns;
        calls += 1;
    }
    for (label, calls, most, groups) in super::scratch::report_readbacks() {
        let entry = s.mesh_groups.entry(label).or_insert((0, 0, 0));
        entry.0 += calls;
        entry.1 = entry.1.max(most);
        entry.2 += groups;
    }
    let all = s
        .totals
        .entry("(every timed command; the rest of the fence wait is between them)".into())
        .or_insert((0, 0.0));
    all.0 += calls;
    all.1 += timed;
    let total = s
        .totals
        .entry("(whole submissions, fence wait)".into())
        .or_insert((0, 0.0));
    total.0 += 1;
    total.1 += gpu_ms * 1e6;
    s.profiled += 1;
    if s.profiled >= SUBMISSIONS {
        s.done = true;
        let n = f64::from(s.profiled);
        let mut rows: Vec<_> = s.totals.iter().collect();
        rows.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
        let lines: Vec<String> = rows
            .iter()
            .take(25)
            .map(|(label, (calls, ns))| {
                format!(
                    "{label}: {:.2} ms a submission over {:.1} calls",
                    ns / n / 1e6,
                    f64::from(*calls) / n
                )
            })
            .collect();
        crate::com::note(format!(
            "LEONIDA_GPU_PROFILE over {} submissions: {}",
            s.profiled,
            lines.join("; ")
        ));
        let mut groups: Vec<_> = s.mesh_groups.iter().collect();
        groups.sort_by_key(|g| std::cmp::Reverse(g.1.2));
        let groups: Vec<String> = groups
            .iter()
            .take(16)
            .map(|(label, (calls, most, all))| {
                format!("{label}: {calls} calls, at most {most} groups in a record, {all} in all")
            })
            .collect();
        if !groups.is_empty() {
            crate::com::note(format!(
                "LEONIDA_GPU_PROFILE indirect mesh groups: {}",
                groups.join("; ")
            ));
        }
    }
}
