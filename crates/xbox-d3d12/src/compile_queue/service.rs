//! Pipeline state objects built off the game's thread.
//!
//! `CreateGraphicsPipelineState` hands the description to [`PipelineService::create_graphics`] and gets a
//! [`PipelineHandle`] back at once; a worker pool translates the shaders and builds the Vulkan pipeline. A draw
//! asks its handle for the pipeline and either waits for that build or skips, by [`DrawPolicy`]. When the service
//! starts it also loads the device's pipeline environment (the pipeline cache file among it) on a thread of its
//! own, and replays the pipelines earlier sessions created from the [`SeenLog`], so the game finds them built.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::seen::{BytecodeStore, Pso, PsoKey, SeenEntry, SeenLog};
use super::used::UsedLog;
use super::{BuildError, CompileQueue, Config, DrawPolicy, Poll, Priority, Stats};
use crate::pipeline::{
    ComputePsoDesc, CreationStats, GraphicsPsoDesc, Pipeline, PipelineEnv, PipelineError, Tier,
};

/// What the service builds pipelines with: the device's pipeline environment, or a stand-in in tests.
pub trait PipelineBuilder: Send + Sync + 'static {
    type Built: Clone + Send + Sync + 'static;

    fn graphics(&self, desc: &GraphicsPsoDesc) -> Result<Self::Built, PipelineError>;
    fn compute(&self, desc: &ComputePsoDesc) -> Result<Self::Built, PipelineError>;
    /// Whether the builder honours [`Tier`]: only then is a pipeline built quick and optimized later.
    fn tiered(&self) -> bool {
        false
    }
    /// Whether a quick build is worth building again optimized.
    fn worth_optimizing(&self, built: &Self::Built) -> bool {
        let _ = built;
        true
    }
    /// As [`graphics`](Self::graphics) at `tier`; a builder without tiers builds as it always does.
    fn graphics_tier(
        &self,
        desc: &GraphicsPsoDesc,
        tier: Tier,
    ) -> Result<Self::Built, PipelineError> {
        let _ = tier;
        self.graphics(desc)
    }
    fn compute_tier(
        &self,
        desc: &ComputePsoDesc,
        tier: Tier,
    ) -> Result<Self::Built, PipelineError> {
        let _ = tier;
        self.compute(desc)
    }
    /// The blob `GetCachedBlob` returns for the pipeline of the description `key`.
    fn cached_blob(&self, key: &PsoKey) -> Vec<u8>;
    /// Writes the driver's pipeline cache to its file.
    fn save_cache(&self) -> Result<(), PipelineError>;
    /// How the driver's creation feedback sorted the pipelines built so far into cache hits and misses.
    fn creation_stats(&self) -> CreationStats {
        CreationStats::default()
    }
}

impl PipelineBuilder for PipelineEnv {
    type Built = Arc<Pipeline>;

    fn graphics(&self, desc: &GraphicsPsoDesc) -> Result<Arc<Pipeline>, PipelineError> {
        self.create_graphics(desc)
    }

    fn compute(&self, desc: &ComputePsoDesc) -> Result<Arc<Pipeline>, PipelineError> {
        self.create_compute(desc)
    }

    fn tiered(&self) -> bool {
        true
    }

    /// Not a pipeline of more than [`OPTIMIZE_WORDS`] of SPIR-V: optimizing the largest translated programs (tens
    /// of megabytes) took the driver minutes and gigabytes each, and the game was stopped for want of memory.
    fn worth_optimizing(&self, built: &Arc<Pipeline>) -> bool {
        built.spirv_words <= OPTIMIZE_WORDS
    }

    fn graphics_tier(
        &self,
        desc: &GraphicsPsoDesc,
        tier: Tier,
    ) -> Result<Arc<Pipeline>, PipelineError> {
        self.create_graphics_tier(desc, tier)
    }

    fn compute_tier(
        &self,
        desc: &ComputePsoDesc,
        tier: Tier,
    ) -> Result<Arc<Pipeline>, PipelineError> {
        self.create_compute_tier(desc, tier)
    }

    fn cached_blob(&self, key: &PsoKey) -> Vec<u8> {
        self.cache.cached_blob(key)
    }

    fn save_cache(&self) -> Result<(), PipelineError> {
        self.cache.save()
    }

    fn creation_stats(&self) -> CreationStats {
        self.creation.stats()
    }
}

pub struct ServiceConfig {
    /// Threads that translate and build; at least one.
    pub workers: usize,
    /// The most the builds running together may weigh, `None` for no cap. A build weighs `base_weight` plus
    /// `weight_per_byte` for each byte of its shaders: translating and building a large shader takes memory in
    /// proportion to its size, which has not been measured here.
    pub memory_budget: Option<u64>,
    pub base_weight: u64,
    pub weight_per_byte: u64,
    /// What a draw does when its pipeline is not ready.
    pub draw_policy: DrawPolicy,
    /// Where `pipelines-seen` is kept and what holds the shader bytecode its records refer to. Without them
    /// nothing is recorded or replayed.
    pub seen: Option<(PathBuf, Arc<dyn BytecodeStore>)>,
    /// Sessions of pipelines the log remembers.
    pub keep_sessions: u64,
    /// How often the pipeline cache file is written while builds are finishing.
    pub save_every: Duration,
    /// Build each pipeline as soon as the game creates it, rather than when a draw or dispatch first uses it. The
    /// game creates about 60,000 at start, as a console's are cheap; built, each keeps driver memory, and a boot
    /// held 24 GB of it within minutes.
    pub prefetch: bool,
    /// Build the pipelines earlier sessions created when the service starts. With a warm driver cache each is
    /// quick to build when a draw first uses it, and building them all at once kept every one of them in the
    /// driver's memory: a boot took 10 GB more within seconds while the replay ran.
    pub replay: bool,
    /// Threads that build optimized the pipelines first built quick. A pipeline the driver's caches hold is taken
    /// from them optimized; one they lack is built with the optimizer off, which takes a fraction of a second where
    /// optimizing a large translated program took up to minutes, and these threads build it again optimized, when
    /// no build a draw waits for is queued, and swap it in. With none, every pipeline is built optimized at once.
    pub upgrade_workers: usize,
}

impl Default for ServiceConfig {
    fn default() -> ServiceConfig {
        ServiceConfig {
            workers: Config::default().workers,
            memory_budget: Some(4 << 30),
            base_weight: 16 << 20,
            weight_per_byte: 1024,
            draw_policy: DrawPolicy::Wait,
            seen: None,
            keep_sessions: 8,
            // A save copies the whole cache, gigabytes of it: every two minutes it kept a core busy in the world
            // and its buffers took the last of the system's commit.
            save_every: Duration::from_secs(600),
            prefetch: false,
            replay: false,
            upgrade_workers: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServiceStats {
    pub queue: Stats,
    /// `create_*` calls, and those whose pipeline an earlier call or the replay had already built or queued.
    pub created: u64,
    pub already_known: u64,
    /// Draws that found their pipeline not ready: those that waited, those skipped, and the time waiting.
    pub draws_waited: u64,
    pub draws_skipped: u64,
    /// Draws dropped because their pipeline failed to build.
    pub draws_failed: u64,
    pub wait_micros: u64,
    pub recorded: u64,
    pub record_errors: u64,
    pub cache_saves: u64,
    /// Pipelines the log named at start.
    pub replayed: usize,
    /// Quick pipelines replaced by optimized builds, and optimized builds that failed.
    pub upgraded: u64,
    pub upgrade_failures: u64,
}

#[derive(Default)]
struct Counters {
    created: AtomicU64,
    already_known: AtomicU64,
    draws_waited: AtomicU64,
    draws_skipped: AtomicU64,
    draws_failed: AtomicU64,
    wait_micros: AtomicU64,
    recorded: AtomicU64,
    record_errors: AtomicU64,
    cache_saves: AtomicU64,
    replayed: AtomicU64,
    upgraded: AtomicU64,
    upgrade_failures: AtomicU64,
}

#[derive(Default)]
struct Upgrades {
    state: Mutex<UpgradeState>,
    ready: Condvar,
}

#[derive(Default)]
struct UpgradeState {
    waiting: VecDeque<(PsoKey, Wanted)>,
    stop: bool,
}

impl Upgrades {
    fn push(&self, key: PsoKey, wanted: Wanted) {
        self.state
            .lock()
            .expect("upgrades")
            .waiting
            .push_back((key, wanted));
        self.ready.notify_one();
    }

    fn stopped(&self) -> bool {
        self.state.lock().expect("upgrades").stop
    }

    fn stop(&self) {
        self.state.lock().expect("upgrades").stop = true;
        self.ready.notify_all();
    }
}

#[derive(Clone)]
enum Wanted {
    Loaded(Arc<Pso>),
    /// Named by the log; its bytecode is read when a worker comes to build it.
    Seen(SeenEntry),
}

struct Environment<B> {
    state: Mutex<Option<Result<Arc<B>, String>>>,
    ready: Condvar,
}

impl<B> Environment<B> {
    fn set(&self, result: Result<Arc<B>, String>) {
        *self.state.lock().expect("environment") = Some(result);
        self.ready.notify_all();
    }

    fn wait(&self) -> Result<Arc<B>, String> {
        let mut state = self.state.lock().expect("environment");
        loop {
            if let Some(result) = &*state {
                return result.clone();
            }
            state = self.ready.wait(state).expect("environment");
        }
    }

    fn get(&self) -> Option<Arc<B>> {
        self.state
            .lock()
            .expect("environment")
            .as_ref()
            .and_then(|r| r.as_ref().ok().cloned())
    }
}

struct Shared<B: PipelineBuilder> {
    env: Environment<B>,
    descs: Mutex<HashMap<PsoKey, Wanted>>,
    log: OnceLock<Arc<SeenLog>>,
    counters: Counters,
    base_weight: u64,
    weight_per_byte: u64,
    /// Builds try the driver's caches first and fall back to quick builds that `upgrades` makes optimized later.
    tiers: bool,
    upgrades: Upgrades,
}

impl<B: PipelineBuilder> Shared<B> {
    fn weight(&self, key: &PsoKey) -> u64 {
        let bytes = match self.descs.lock().expect("descriptions").get(key) {
            Some(Wanted::Loaded(pso)) => u64::from(pso.bytecode_len()),
            Some(Wanted::Seen(entry)) => u64::from(entry.bytecode_len()),
            None => 0,
        };
        self.base_weight + bytes * self.weight_per_byte
    }

    /// Forgets the descriptions of pipelines that are done: one a `create` call stored just as its build ended
    /// would otherwise stay.
    fn sweep(&self, queue: &CompileQueue<PsoKey, B::Built>) {
        let keys: Vec<PsoKey> = self
            .descs
            .lock()
            .expect("descriptions")
            .keys()
            .copied()
            .collect();
        let done: Vec<PsoKey> = keys
            .into_iter()
            .filter(|key| queue.poll(key).is_some_and(|p| !p.is_pending()))
            .collect();
        let mut descs = self.descs.lock().expect("descriptions");
        for key in done {
            descs.remove(&key);
        }
    }

    fn build(&self, key: &PsoKey) -> Result<B::Built, BuildError> {
        let env = self
            .env
            .wait()
            .map_err(|e| BuildError(format!("the pipeline environment is not available: {e}")))?;
        let wanted = self
            .descs
            .lock()
            .expect("descriptions")
            .get(key)
            .cloned()
            .ok_or_else(|| BuildError::from("no description for the pipeline"))?;
        let code = match &wanted {
            Wanted::Loaded(pso) => pso.bytecode_len(),
            Wanted::Seen(entry) => entry.bytecode_len(),
        };
        let name: String = key[..8].iter().map(|b| format!("{b:02x}")).collect();
        let _slot = (!self.tiers).then(|| wait_for_commit(&name, u64::from(code)));
        if u64::from(code) >= BIG_CODE {
            crate::com::note(format!(
                "pipeline {name}: building from {} KiB of console code, {} MiB of the process private",
                code >> 10,
                private_bytes() >> 20
            ));
        }
        let (started, before) = (Instant::now(), private_bytes());
        let built = self.build_from(key, &env, wanted);
        let (took, grew) = (started.elapsed(), private_bytes().saturating_sub(before));
        if took >= SLOW_BUILD || grew >= HEAVY_BUILD {
            crate::com::note(format!(
                "pipeline {} built in {:.1} s, and the process grew {} MiB meanwhile ({})",
                key[..8]
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>(),
                took.as_secs_f64(),
                grew >> 20,
                if built.is_ok() { "built" } else { "failed" }
            ));
        }
        self.descs.lock().expect("descriptions").remove(key);
        built
    }

    fn load(&self, wanted: &Wanted) -> Result<Arc<Pso>, BuildError> {
        match wanted {
            Wanted::Loaded(pso) => Ok(pso.clone()),
            Wanted::Seen(entry) => {
                let log = self
                    .log
                    .get()
                    .ok_or_else(|| BuildError::from("no log to read the pipeline from"))?;
                Ok(Arc::new(
                    entry
                        .load(&**log.bytecode())
                        .map_err(|e| BuildError(e.to_string()))?,
                ))
            }
        }
    }

    fn build_tier(env: &B, pso: &Pso, tier: Tier) -> Result<B::Built, PipelineError> {
        match pso {
            Pso::Graphics(desc) => env.graphics_tier(desc, tier),
            Pso::Compute(desc) => env.compute_tier(desc, tier),
        }
    }

    fn build_from(&self, key: &PsoKey, env: &B, wanted: Wanted) -> Result<B::Built, BuildError> {
        let pso = self.load(&wanted)?;
        // Every pipeline is built quick first, even one the driver's caches hold optimized: NVIDIA's driver
        // compiled the whole optimized pipeline for a cache-only build (`Tier::Cached`), 20 s and 5 GB for a large
        // compute program, where a quick build takes a fraction of a second. The optimizing thread finds cached
        // pipelines in a moment.
        if self.tiers && env.tiered() {
            let quick =
                Self::build_tier(env, &pso, Tier::Quick).map_err(|e| BuildError(e.to_string()))?;
            if env.worth_optimizing(&quick) {
                self.upgrades.push(*key, wanted);
            }
            return Ok(quick);
        }
        Self::build_tier(env, &pso, Tier::configured()).map_err(|e| BuildError(e.to_string()))
    }
}

struct Inner<B: PipelineBuilder> {
    shared: Arc<Shared<B>>,
    queue: Arc<CompileQueue<PsoKey, B::Built>>,
    skip: AtomicBool,
    prefetch: bool,
    /// The pipelines draws waited for, this session and earlier ones (`pipelines-used` beside the seen log).
    used: Option<Arc<UsedLog>>,
    seen: Mutex<Option<mpsc::Sender<Created>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl<B: PipelineBuilder> Inner<B> {
    fn policy(&self) -> DrawPolicy {
        if self.skip.load(Ordering::Relaxed) {
            DrawPolicy::Skip
        } else {
            DrawPolicy::Wait
        }
    }

    fn stop_threads(&self) {
        self.seen.lock().expect("seen channel").take();
        self.shared.upgrades.stop();
        for thread in self.threads.lock().expect("threads").drain(..) {
            let _ = thread.join();
        }
    }
}

impl<B: PipelineBuilder> Drop for Inner<B> {
    fn drop(&mut self) {
        self.stop_threads();
    }
}

/// A pipeline the game created, to be asked for when a draw needs it.
pub struct PipelineHandle<B: PipelineBuilder> {
    key: PsoKey,
    inner: Arc<Inner<B>>,
}

impl<B: PipelineBuilder> Clone for PipelineHandle<B> {
    fn clone(&self) -> Self {
        PipelineHandle {
            key: self.key,
            inner: self.inner.clone(),
        }
    }
}

/// What a draw gets from its handle.
pub enum Resolved<T> {
    Ready(T),
    /// Still building: the draw is skipped this frame.
    NotReady,
    /// The pipeline could not be built; the reason is kept.
    Failed(Arc<str>),
}

impl<T> Resolved<T> {
    pub fn ready(self) -> Option<T> {
        match self {
            Resolved::Ready(built) => Some(built),
            _ => None,
        }
    }
}

impl<B: PipelineBuilder> PipelineHandle<B> {
    /// Equal for descriptions that build the same pipeline.
    pub fn key(&self) -> &PsoKey {
        &self.key
    }

    /// The pipeline for a draw, by the configured [`DrawPolicy`].
    pub fn resolve(&self) -> Resolved<B::Built> {
        self.resolve_with(self.inner.policy())
    }

    pub fn resolve_with(&self, policy: DrawPolicy) -> Resolved<B::Built> {
        let queue = &self.inner.queue;
        let counters = &self.inner.shared.counters;
        if let Some(known) = queue.poll(&self.key)
            && !known.is_pending()
        {
            if matches!(known, Poll::Failed(_)) {
                counters.draws_failed.fetch_add(1, Ordering::Relaxed);
            }
            return Self::answer(known);
        }
        if let Some(used) = &self.inner.used {
            used.record(&self.key);
        }
        match policy {
            DrawPolicy::Skip => {
                counters.draws_skipped.fetch_add(1, Ordering::Relaxed);
                Self::answer(queue.for_draw(&self.key, DrawPolicy::Skip))
            }
            DrawPolicy::Wait => {
                let started = Instant::now();
                let answer = queue.for_draw(&self.key, DrawPolicy::Wait);
                counters.draws_waited.fetch_add(1, Ordering::Relaxed);
                counters
                    .wait_micros
                    .fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
                Self::answer(answer)
            }
        }
    }

    fn answer(poll: Poll<B::Built>) -> Resolved<B::Built> {
        match poll {
            Poll::Ready(built) => Resolved::Ready((*built).clone()),
            Poll::Pending => Resolved::NotReady,
            Poll::Failed(why) => Resolved::Failed(why),
        }
    }

    /// Asks for the build at a draw's priority and waits for it until `deadline` at the latest.
    pub fn wait_until(&self, deadline: Instant) {
        if let Some(used) = &self.inner.used {
            used.record(&self.key);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        let _ = if left.is_zero() {
            self.inner.queue.request(&self.key, Priority::Needed)
        } else {
            self.inner.queue.request_wait(&self.key, left)
        };
    }

    /// Asks for the build at a draw's priority and returns at once.
    pub fn request(&self) {
        if let Some(used) = &self.inner.used {
            used.record(&self.key);
        }
        let _ = self.inner.queue.request(&self.key, Priority::Needed);
    }

    /// The pipeline if it is built, without asking for it to be built sooner.
    pub fn ready(&self) -> Option<B::Built> {
        match self.inner.queue.poll(&self.key)? {
            Poll::Ready(built) => Some((*built).clone()),
            _ => None,
        }
    }

    /// The blob `GetCachedBlob` returns: it names the device, driver and description, not the pipeline, so it
    /// does not wait for the build, only for the environment.
    pub fn cached_blob(&self) -> Option<Vec<u8>> {
        let env = self.inner.shared.env.wait().ok()?;
        Some(env.cached_blob(&self.key))
    }
}

pub struct PipelineService<B: PipelineBuilder> {
    inner: Arc<Inner<B>>,
}

impl<B: PipelineBuilder> PipelineService<B> {
    /// Starts the service. `load` makes the builder on a thread of its own: open the pipeline cache file, the
    /// shader store and everything else slow there, and `create_*` calls in the meantime only queue.
    pub fn start(
        config: ServiceConfig,
        load: impl FnOnce() -> Result<B, PipelineError> + Send + 'static,
    ) -> PipelineService<B> {
        let shared = Arc::new(Shared {
            env: Environment {
                state: Mutex::new(None),
                ready: Condvar::new(),
            },
            descs: Mutex::new(HashMap::new()),
            log: OnceLock::new(),
            counters: Counters::default(),
            base_weight: config.base_weight,
            weight_per_byte: config.weight_per_byte,
            tiers: config.upgrade_workers > 0 && Tier::configured() == Tier::Optimized,
            upgrades: Upgrades::default(),
        });
        let weighing = shared.clone();
        let building = shared.clone();
        let queue = Arc::new(CompileQueue::weighted(
            Config {
                workers: config.workers,
                worker_init: None,
                persist: None,
                memory_budget: config.memory_budget,
            },
            move |key: &PsoKey| weighing.weight(key),
            move |key: &PsoKey| building.build(key),
        ));
        let mut threads = Vec::new();

        let loading = shared.clone();
        threads.push(
            std::thread::Builder::new()
                .name("leonida-pipeline-env".into())
                .spawn(move || {
                    let result = load().map(Arc::new).map_err(|e| e.to_string());
                    loading.env.set(result);
                })
                .expect("spawning the environment thread"),
        );

        if shared.tiers {
            for n in 0..config.upgrade_workers {
                let (shared, queue) = (shared.clone(), queue.clone());
                threads.push(
                    std::thread::Builder::new()
                        .name(format!("leonida-pipeline-optimize-{n}"))
                        .spawn(move || upgrade_thread(&shared, &queue))
                        .expect("spawning an optimizing thread"),
                );
            }
        }

        let (sender, receiver) = mpsc::channel::<Created>();
        let seen = config.seen.is_some().then_some(sender);
        let used = config.seen.as_ref().map(|(path, _)| {
            let log = UsedLog::open(&path.with_file_name("pipelines-used"));
            crate::com::note(format!(
                "pipelines: {} that earlier sessions drew with are built from the log at start",
                log.earlier_count()
            ));
            Arc::new(log)
        });
        if let Some((path, bytecode)) = config.seen {
            let shared = shared.clone();
            let queue = queue.clone();
            let settings = LogSettings {
                keep: config.keep_sessions,
                save_every: config.save_every,
                replay: config.replay,
                used: used.clone(),
            };
            threads.push(
                std::thread::Builder::new()
                    .name("leonida-pipeline-seen".into())
                    .spawn(move || {
                        seen_thread(&shared, &queue, &path, bytecode, settings, &receiver)
                    })
                    .expect("spawning the log thread"),
            );
        }
        PipelineService {
            inner: Arc::new(Inner {
                shared,
                queue,
                skip: AtomicBool::new(config.draw_policy == DrawPolicy::Skip),
                prefetch: config.prefetch,
                used,
                seen: Mutex::new(seen),
                threads: Mutex::new(threads),
            }),
        }
    }

    pub fn create_graphics(&self, desc: GraphicsPsoDesc) -> PipelineHandle<B> {
        self.create(Pso::Graphics(Box::new(desc)))
    }

    pub fn create_compute(&self, desc: ComputePsoDesc) -> PipelineHandle<B> {
        self.create(Pso::Compute(desc))
    }

    /// Queues the build and returns. A description the service already has built or queued (from an earlier call
    /// or the replay) is not built again.
    pub fn create(&self, pso: Pso) -> PipelineHandle<B> {
        let inner = &self.inner;
        let shared = &inner.shared;
        shared.counters.created.fetch_add(1, Ordering::Relaxed);
        let key = pso.key();
        let pso = Arc::new(pso);
        let known = inner.queue.poll(&key);
        match known {
            Some(Poll::Ready(_) | Poll::Failed(_)) => {
                shared
                    .counters
                    .already_known
                    .fetch_add(1, Ordering::Relaxed);
            }
            _ => {
                if known.is_some() {
                    shared
                        .counters
                        .already_known
                        .fetch_add(1, Ordering::Relaxed);
                }
                shared
                    .descs
                    .lock()
                    .expect("descriptions")
                    .insert(key, Wanted::Loaded(pso.clone()));
                let used_before = inner.used.as_ref().is_some_and(|u| u.used_before(&key));
                if inner.prefetch || used_before {
                    let after = inner.queue.request(&key, Priority::Prefetch);
                    if !after.is_pending() {
                        shared.descs.lock().expect("descriptions").remove(&key);
                    }
                }
            }
        }
        if let Some(sender) = &*inner.seen.lock().expect("seen channel") {
            let _ = sender.send((key, pso));
        }
        PipelineHandle {
            key,
            inner: inner.clone(),
        }
    }

    pub fn stats(&self) -> ServiceStats {
        let c = &self.inner.shared.counters;
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        ServiceStats {
            queue: self.inner.queue.stats(),
            created: load(&c.created),
            already_known: load(&c.already_known),
            draws_waited: load(&c.draws_waited),
            draws_skipped: load(&c.draws_skipped),
            draws_failed: load(&c.draws_failed),
            wait_micros: load(&c.wait_micros),
            recorded: load(&c.recorded),
            record_errors: load(&c.record_errors),
            cache_saves: load(&c.cache_saves),
            replayed: load(&c.replayed) as usize,
            upgraded: load(&c.upgraded),
            upgrade_failures: load(&c.upgrade_failures),
        }
    }

    /// What a draw does when its pipeline is not ready.
    pub fn draw_policy(&self) -> DrawPolicy {
        self.inner.policy()
    }

    /// Changes the policy for draws from now on, handles that already exist included.
    pub fn set_draw_policy(&self, policy: DrawPolicy) {
        self.inner
            .skip
            .store(policy == DrawPolicy::Skip, Ordering::Relaxed);
    }

    /// Stops recording and replaying: the log is flushed and the pipeline cache written if builds finished since
    /// it last was, and the log and environment threads end. Pipelines already created stay usable and builds
    /// already queued still run; what is created later is built but no longer recorded.
    pub fn shutdown(&self) {
        self.inner.stop_threads();
    }

    /// Waits until the environment is loaded; false if it could not be.
    pub fn wait_environment(&self) -> Result<(), String> {
        self.inner.shared.env.wait().map(|_| ())
    }

    /// Waits until nothing is queued or building, up to `timeout`.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        self.inner.queue.wait_idle(timeout)
    }

    /// Writes the pipeline cache now, if the environment is loaded.
    pub fn save_cache(&self) -> Result<(), PipelineError> {
        match self.inner.shared.env.get() {
            Some(env) => {
                env.save_cache()?;
                self.inner
                    .shared
                    .counters
                    .cache_saves
                    .fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// The session the log is writing, once it has been opened.
    pub fn session(&self) -> Option<u64> {
        self.inner.shared.log.get().map(|log| log.session())
    }
}

/// The periodic note: what the game created and the queue built, then, once the environment is loaded, how many
/// builds the application's pipeline cache answered.
fn pipelines_note(created: u64, s: &Stats, cache: Option<CreationStats>) -> String {
    let mut text = format!(
        "pipelines: {created} created by the game, {} built, {} building, {} queued, {} failed",
        s.built, s.building, s.queued, s.failed
    );
    if let Some(cache) = cache {
        text += &format!("; {}", cache.describe());
    }
    text
}

/// A pipeline the game created, with its key, on its way to the log.
type Created = (PsoKey, Arc<Pso>);

/// How many queued pipelines the log thread takes in one go before it writes them.
const RECORD_BATCH: usize = 4096;

/// How often the counts of pipelines created and built are noted.
const COUNT_EVERY: Duration = Duration::from_secs(30);

/// A build this slow is noted with its key, to find the shaders the driver struggles with.
const SLOW_BUILD: Duration = Duration::from_secs(2);
/// A build while the process grew this much is noted too: the driver's compiler keeps its working memory.
const HEAVY_BUILD: u64 = 512 << 20;

/// Console code this large is noted before its pipeline is built: translating and compiling one took the process
/// up by gigabytes for a few seconds, and on a machine near its commit limit that ended the process.
const BIG_CODE: u64 = 256 << 10;

/// A build waits while the system has less commit than this left: a draw then waits or is skipped instead of the
/// process running out of memory. Giving up after a while and building anyway ran a machine out of commit as the
/// world loaded, with 3.6 GiB left and a large program to compile.
const COMMIT_FLOOR: u64 = 8 << 30;
const COMMIT_NOTE_EVERY: Duration = Duration::from_secs(60);
/// What one build is counted to take while it runs: the driver's compiler took 1 to 4 GiB a large program.
const COMMIT_PER_BUILD: u64 = 3 << 30;
/// What a build of a program under [`BIG_CODE`] of console code is counted to take. Counting every build at
/// [`COMMIT_PER_BUILD`] let one build run at a time once the world had the machine down to ten-odd GiB of commit,
/// and 955 pipelines waited behind three while the world drew black.
const COMMIT_PER_SMALL_BUILD: u64 = 256 << 20;

/// What a build from `code` bytes of console code is counted to take.
pub fn build_weight(code: u64) -> u64 {
    if code >= BIG_CODE {
        COMMIT_PER_BUILD
    } else {
        COMMIT_PER_SMALL_BUILD
    }
}

/// Builds running now, each counted against the system's commit before another starts.
static BUILDING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Waits until the system's commit covers the floor and every build already running, then counts this one in;
/// the guard counts it out.
fn wait_for_commit(name: &str, code: u64) -> BuildSlot {
    let weight = build_weight(code);
    let mut noted: Option<Instant> = None;
    loop {
        let reserved = BUILDING.load(Ordering::Acquire);
        if commit_left() >= COMMIT_FLOOR + reserved + weight
            && BUILDING
                .compare_exchange(reserved, reserved + weight, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return BuildSlot(weight);
        }
        if noted.is_none_or(|at| at.elapsed() >= COMMIT_NOTE_EVERY) {
            crate::com::note(format!(
                "pipeline {name} waits to build: {} MiB of the system's commit left",
                commit_left() >> 20
            ));
            noted = Some(Instant::now());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The commit a running build is counted to take, given back when it ends.
struct BuildSlot(u64);

impl Drop for BuildSlot {
    fn drop(&mut self) {
        BUILDING.fetch_sub(self.0, Ordering::AcqRel);
    }
}

/// Physical memory free now, in bytes.
#[cfg(windows)]
pub fn free_ram() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: a zeroed structure with its length set, which the call fills.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut status) == 0 {
            0
        } else {
            status.ullAvailPhys
        }
    }
}

#[cfg(not(windows))]
pub fn free_ram() -> u64 {
    u64::MAX
}

/// What is left of the system's commit limit (RAM and page file).
#[cfg(windows)]
pub(crate) fn commit_left() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: a zeroed structure with its length set, which the call fills.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut status) == 0 {
            u64::MAX
        } else {
            status.ullAvailPageFile
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn commit_left() -> u64 {
    u64::MAX
}

/// The process's private (committed) bytes.
#[cfg(windows)]
pub(crate) fn private_bytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: an all-zero counters structure sized for the call, which fills it for this process.
    unsafe {
        let mut counters: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let ok = K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            counters.cb,
        );
        if ok == 0 {
            0
        } else {
            counters.PrivateUsage as u64
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn private_bytes() -> u64 {
    0
}

/// What the log thread keeps, how often it saves the cache, and whether it builds what earlier sessions created.
#[derive(Clone)]
struct LogSettings {
    keep: u64,
    save_every: Duration,
    replay: bool,
    used: Option<Arc<UsedLog>>,
}

/// Opens the log, queues what earlier sessions created, then writes what this session creates and saves the
/// pipeline cache now and then, until the service is dropped.
fn seen_thread<B: PipelineBuilder>(
    shared: &Shared<B>,
    queue: &CompileQueue<PsoKey, B::Built>,
    path: &std::path::Path,
    bytecode: Arc<dyn BytecodeStore>,
    settings: LogSettings,
    receiver: &mpsc::Receiver<Created>,
) {
    let LogSettings {
        keep,
        save_every,
        replay,
        used,
    } = settings;
    let log = match SeenLog::open(path, bytecode, keep) {
        Ok(log) => Arc::new(log),
        Err(_) => {
            shared
                .counters
                .record_errors
                .fetch_add(1, Ordering::Relaxed);
            for _ in receiver {}
            return;
        }
    };
    let _ = shared.log.set(log.clone());
    // Without the whole replay, the pipelines earlier sessions drew with are built from the log at once, before
    // the game gets to create them.
    let warm: Vec<SeenEntry> = match (replay, &used) {
        (true, _) => log.warm_list().to_vec(),
        (false, Some(used)) => log
            .warm_list()
            .iter()
            .filter(|entry| used.used_before(&entry.key))
            .cloned()
            .collect(),
        (false, None) => Vec::new(),
    };
    if !replay {
        log.release_warm();
    }
    let warm = &warm[..];
    {
        let mut descs = shared.descs.lock().expect("descriptions");
        for entry in warm {
            descs
                .entry(entry.key)
                .or_insert_with(|| Wanted::Seen(entry.clone()));
        }
    }
    queue.warm(warm.iter().map(|entry| entry.key));
    shared
        .counters
        .replayed
        .store(warm.len() as u64, Ordering::Relaxed);

    let progress = || queue.stats().built + shared.counters.upgraded.load(Ordering::Relaxed);
    let mut saved_at = (Instant::now(), progress());
    let mut swept_at = 0;
    let mut counted_at = Instant::now();
    loop {
        if counted_at.elapsed() >= COUNT_EVERY {
            counted_at = Instant::now();
            let s = queue.stats();
            crate::com::note(pipelines_note(
                shared.counters.created.load(Ordering::Relaxed),
                &s,
                shared.env.get().map(|env| env.creation_stats()),
            ));
        }
        match receiver.recv_timeout(
            save_every
                .min(Duration::from_secs(5))
                .max(Duration::from_millis(10)),
        ) {
            Ok(first) => {
                let mut next = Some(first);
                let mut taken = 0;
                while let Some((key, pso)) = next {
                    match log.record_keyed(key, &pso) {
                        Ok(true) => {
                            shared.counters.recorded.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(false) => {}
                        Err(_) => {
                            shared
                                .counters
                                .record_errors
                                .fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    taken += 1;
                    next = if taken < RECORD_BATCH {
                        receiver.try_recv().ok()
                    } else {
                        None
                    };
                }
                if log.write_pending().is_err() {
                    shared
                        .counters
                        .record_errors
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let built = progress();
        if built != swept_at {
            swept_at = built;
            shared.sweep(queue);
        }
        if built != saved_at.1 && saved_at.0.elapsed() >= save_every {
            if let Some(env) = shared.env.get()
                && env.save_cache().is_ok()
            {
                shared.counters.cache_saves.fetch_add(1, Ordering::Relaxed);
            }
            saved_at = (Instant::now(), built);
        }
    }
    let _ = log.flush();
    if progress() != saved_at.1
        && let Some(env) = shared.env.get()
        && env.save_cache().is_ok()
    {
        shared.counters.cache_saves.fetch_add(1, Ordering::Relaxed);
    }
}

/// The largest pipeline, in SPIR-V words, built again optimized: 4 MiB.
const OPTIMIZE_WORDS: usize = 1 << 20;

/// How long a pipeline an optimized build replaced is kept: a submission that bound it may still be running.
const RETIRE_AFTER: Duration = Duration::from_secs(10);
const UPGRADE_NOTE_EVERY: u64 = 100;

#[cfg(windows)]
fn lower_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST,
    };
    // SAFETY: the pseudo handle names the calling thread.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST) };
}

#[cfg(not(windows))]
fn lower_priority() {}

/// Builds optimized the pipelines that were built quick, one at a time, while no build a draw waits for is queued,
/// and swaps each in.
fn upgrade_thread<B: PipelineBuilder>(shared: &Shared<B>, queue: &CompileQueue<PsoKey, B::Built>) {
    lower_priority();
    let mut retired: VecDeque<(Instant, Arc<B::Built>)> = VecDeque::new();
    loop {
        while retired
            .front()
            .is_some_and(|(at, _)| at.elapsed() >= RETIRE_AFTER)
        {
            retired.pop_front();
        }
        let (key, wanted) = {
            let mut state = shared.upgrades.state.lock().expect("upgrades");
            if state.stop {
                return;
            }
            match state.waiting.pop_front() {
                Some(next) => next,
                None => {
                    let _ = shared
                        .upgrades
                        .ready
                        .wait_timeout(state, RETIRE_AFTER)
                        .expect("upgrades");
                    continue;
                }
            }
        };
        loop {
            if shared.upgrades.stopped() {
                return;
            }
            let s = queue.stats();
            if s.queued == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let Ok(env) = shared.env.wait() else {
            return;
        };
        let name: String = key[..8].iter().map(|b| format!("{b:02x}")).collect();
        let code = match &wanted {
            Wanted::Loaded(pso) => pso.bytecode_len(),
            Wanted::Seen(entry) => entry.bytecode_len(),
        };
        let _slot = wait_for_commit(&name, u64::from(code));
        let started = Instant::now();
        let built = shared.load(&wanted).and_then(|pso| {
            Shared::<B>::build_tier(&env, &pso, Tier::Optimized)
                .map_err(|e| BuildError(e.to_string()))
        });
        let counters = &shared.counters;
        match built {
            Ok(pipeline) => {
                if let Some(old) = queue.replace(&key, pipeline) {
                    retired.push_back((Instant::now(), old));
                }
                let done = counters.upgraded.fetch_add(1, Ordering::Relaxed) + 1;
                if done.is_multiple_of(UPGRADE_NOTE_EVERY) {
                    let waiting = shared
                        .upgrades
                        .state
                        .lock()
                        .expect("upgrades")
                        .waiting
                        .len();
                    crate::com::note(format!(
                        "pipelines: {done} optimized builds swapped in, {waiting} waiting"
                    ));
                }
            }
            Err(e) => {
                counters.upgrade_failures.fetch_add(1, Ordering::Relaxed);
                crate::com::note(format!(
                    "pipeline {name}: the optimized build failed ({}); the quick one stays",
                    e.0
                ));
            }
        }
        if started.elapsed() >= SLOW_BUILD {
            crate::com::note(format!(
                "pipeline {name}: optimized in {:.1} s",
                started.elapsed().as_secs_f64()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_note_adds_cache_hits_and_misses_once_the_environment_is_loaded() {
        let stats = Stats {
            built: 12,
            building: 3,
            queued: 4,
            failed: 1,
            ..Stats::default()
        };
        assert_eq!(
            pipelines_note(20, &stats, None),
            "pipelines: 20 created by the game, 12 built, 3 building, 4 queued, 1 failed"
        );
        let cache = CreationStats {
            hits: 9,
            misses: 3,
            miss_nanos: 6_000_000_000,
            unreported: 0,
        };
        assert_eq!(
            pipelines_note(20, &stats, Some(cache)),
            "pipelines: 20 created by the game, 12 built, 3 building, 4 queued, 1 failed; \
             9 cache hits, 3 misses (6.0 s, 2000 ms each)"
        );
    }
}
