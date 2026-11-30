use std::collections::{BTreeMap, HashMap, HashSet};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use shader_container::CarvedShader;
use shader_store::{
    Built, Key, PipelineOutcome, Record, Source, Store, container_programs, key_hex,
    translate_with_facts,
};

use crate::cli::PipelinesArgs;
use crate::game_env::GameEnv;
use xbox_d3d12::pipeline::Tier;
use crate::pipeline_work::{Outcomes, Partners, Selection, for_each_container, graphics_build};

const BATCH: usize = 256;
/// Compute programs take seconds to minutes each, so their results are kept more often.
const COMPUTE_BATCH: usize = 8;
const SAVE_EVERY: Duration = Duration::from_secs(300);
const DATABASE: &str = "leonida.db";
/// The cache the game's device opens, so what is built here is found when the game runs.
const CACHE: &str = "game-pipelines.cache";

/// Which programs a pass builds. Both go through the game's own device environment, so what is built is what
/// the game's device asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    Compute,
    Graphics,
}

/// Mixed into the device id of graphics outcomes: ones stored before graphics pipelines were built in the game's
/// environment describe pipelines the game never asks for, so a run builds those programs again.
const GAME_ENV_GRAPHICS: u64 = 0x67e1_0001_0000_0001;

/// The id a pass stores its outcomes under, for the GPU and driver `device` names.
fn outcome_device(pass: Pass, device: u64) -> u64 {
    match pass {
        Pass::Compute => device,
        Pass::Graphics => device ^ GAME_ENV_GRAPHICS,
    }
}

#[derive(Default)]
struct Counts {
    containers: usize,
    programs: usize,
    /// Programs repeated in other containers of this run.
    repeated: usize,
    /// Programs stored by an earlier run with this translator and built on this GPU.
    skipped: usize,
    translated: usize,
    pipelines: usize,
    /// Pipelines identical to one built earlier in this run.
    shared: usize,
    translation_failures: BTreeMap<String, (usize, String)>,
    pipeline_failures: BTreeMap<String, (usize, String)>,
    /// Seconds spent translating and building, summed over the workers.
    translating: f64,
    building: f64,
    /// The slowest translation and build, with the program's name.
    slowest_translation: (f64, String),
    slowest_build: (f64, String),
}

fn note(failures: &mut BTreeMap<String, (usize, String)>, error: String, name: &str) {
    println!("failed: {name}: {error}");
    let entry = failures.entry(error).or_default();
    entry.0 += 1;
    if entry.1.is_empty() {
        entry.1 = name.to_string();
    }
}

struct Run<'a> {
    pass: Pass,
    store: &'a Store,
    env: &'a GameEnv,
    last_save: Mutex<Instant>,
    device: u64,
    each: bool,
    outcomes: Outcomes,
    seen: Mutex<HashSet<Key>>,
    batch: Mutex<Vec<(Key, Record)>>,
    code_bases: Mutex<Vec<(Key, bool)>>,
    saving: Mutex<()>,
    counts: Mutex<Counts>,
    errors: Mutex<Vec<String>>,
}

impl Run<'_> {
    fn fail(&self, error: impl std::fmt::Display) {
        println!("error: {error}");
        self.errors
            .lock()
            .expect("no worker panicked")
            .push(error.to_string());
    }

    /// Writes the finished programs in one transaction, then the pipeline cache they were built into.
    fn flush(&self) {
        let batch = std::mem::take(&mut *self.batch.lock().expect("no worker panicked"));
        if !batch.is_empty()
            && let Err(error) = self.store.put_batch(&batch)
        {
            return self.fail(error);
        }
        let facts = std::mem::take(&mut *self.code_bases.lock().expect("no worker panicked"));
        if !facts.is_empty()
            && let Err(error) = self.store.put_code_bases(&facts)
        {
            return self.fail(error);
        }
        self.save_cache(false);
    }

    /// Writes the pipeline cache: always when `force`, otherwise once `SAVE_EVERY` has passed since the last time.
    fn save_cache(&self, force: bool) {
        let mut last = self.last_save.lock().expect("no worker panicked");
        if !force && last.elapsed() < SAVE_EVERY && self.pass == Pass::Compute {
            return;
        }
        *last = Instant::now();
        let _saving = self.saving.lock().expect("no worker panicked");
        if let Err(error) = self.env.save() {
            self.fail(error);
        }
    }

    fn push(&self, key: Key, record: Record) {
        let full = {
            let mut batch = self.batch.lock().expect("no worker panicked");
            batch.push((key, record));
            batch.len()
                >= match self.pass {
                    Pass::Compute => COMPUTE_BATCH,
                    Pass::Graphics => BATCH,
                }
        };
        if full {
            self.flush();
        }
    }

    fn container(&self, partners: &mut Partners, shader: &CarvedShader) {
        let compute = shader.stage.is_some_and(|stage| stage.short_name() == "cs");
        if compute != (self.pass == Pass::Compute) {
            return;
        }
        self.counts.lock().expect("no worker panicked").containers += 1;
        let sources = match container_programs(shader.stage, &shader.dxbc) {
            Ok(sources) => sources,
            Err(error) => {
                let mut counts = self.counts.lock().expect("no worker panicked");
                return note(&mut counts.translation_failures, error, &shader.name);
            }
        };
        for source in sources {
            let key = source.key();
            if !self.seen.lock().expect("no worker panicked").insert(key) {
                self.counts.lock().expect("no worker panicked").repeated += 1;
                continue;
            }
            self.counts.lock().expect("no worker panicked").programs += 1;
            let stored = match self.store.current(&source) {
                Ok(stored) => stored,
                Err(error) => return self.fail(format!("{}: {error}", shader.name)),
            };
            let overridden = self.store.override_path(&key).is_some();
            if let Some(record) = &stored
                && !overridden
                && (record.error.is_some()
                    || record
                        .pipeline
                        .as_ref()
                        .is_some_and(|p| p.device == self.device))
            {
                self.counts.lock().expect("no worker panicked").skipped += 1;
                continue;
            }
            let (mut record, built) = match stored {
                Some(record) => {
                    let built = record.built();
                    (record, built)
                }
                None => {
                    self.counts.lock().expect("no worker panicked").translated += 1;
                    let translating = Instant::now();
                    let (record, built, uses) = translate_with_facts(&source, None);
                    {
                        let took = translating.elapsed().as_secs_f64();
                        let mut counts = self.counts.lock().expect("no worker panicked");
                        counts.translating += took;
                        if took > counts.slowest_translation.0 {
                            counts.slowest_translation = (took, shader.name.to_string());
                        }
                    }
                    if let Some(uses) = uses {
                        self.code_bases
                            .lock()
                            .expect("no worker panicked")
                            .push((key, uses));
                    }
                    (record, built)
                }
            };
            let program = self.store.resolve_with(key, record.clone(), built);
            if let Some(error) = &program.override_error {
                println!("override not used: {error}");
            }
            let built = match program.built {
                Ok(built) => built,
                Err(error) => {
                    let mut counts = self.counts.lock().expect("no worker panicked");
                    note(
                        &mut counts.translation_failures,
                        format!("translation: {error}"),
                        &shader.name,
                    );
                    drop(counts);
                    self.push(key, record);
                    continue;
                }
            };
            let started = Instant::now();
            let (outcome, shared) = match self.pass {
                Pass::Compute => build_compute(self.env, shader, &built, &self.outcomes),
                Pass::Graphics => {
                    build_graphics(self.env, partners, &source, &built, &self.outcomes)
                }
            };
            if self.each {
                println!(
                    "{}: {} {} KiB, {:.2} s{} ({})",
                    shader.name,
                    built.kind(),
                    built.spirv().len() / 256,
                    started.elapsed().as_secs_f64(),
                    if shared { ", shared" } else { "" },
                    key_hex(&key)
                );
            }
            {
                let took = started.elapsed().as_secs_f64();
                let mut counts = self.counts.lock().expect("no worker panicked");
                counts.building += took;
                if took > counts.slowest_build.0 {
                    counts.slowest_build = (took, shader.name.to_string());
                }
                counts.pipelines += 1;
                counts.shared += usize::from(shared);
                if let Err(error) = &outcome {
                    note(&mut counts.pipeline_failures, error.clone(), &shader.name);
                }
            }
            record.pipeline = Some(PipelineOutcome {
                device: self.device,
                error: outcome.err(),
            });
            self.push(key, record);
        }
    }
}

/// Builds a compute container's pipeline in the game's environment unless an identical program was built before.
fn build_compute(
    env: &GameEnv,
    shader: &CarvedShader,
    built: &shader_store::Built,
    outcomes: &Outcomes,
) -> (Result<(), String>, bool) {
    let fingerprint = built.fingerprint();
    let earlier = outcomes
        .lock()
        .expect("no worker panicked")
        .get(&fingerprint)
        .cloned();
    if let Some(outcome) = earlier {
        return (outcome, true);
    }
    let outcome = env
        .build(&shader.dxbc)
        .map_err(|error| format!("compute pipeline: {error}"));
    outcomes
        .lock()
        .expect("no worker panicked")
        .insert(fingerprint, outcome.clone());
    (outcome, false)
}

/// Builds the pipeline of a graphics program in the game's environment unless an identical program was built
/// before.
fn build_graphics(
    env: &GameEnv,
    partners: &mut Partners,
    source: &Source,
    built: &Built,
    outcomes: &Outcomes,
) -> (Result<(), String>, bool) {
    let fingerprint = built.fingerprint();
    let earlier = outcomes
        .lock()
        .expect("no worker panicked")
        .get(&fingerprint)
        .cloned();
    if let Some(outcome) = earlier {
        return (outcome, true);
    }
    let outcome = graphics_build(partners, source, built).and_then(|build| {
        env.build_graphics(&build)
            .map_err(|error| format!("{} pipeline: {error}", built.kind()))
    });
    outcomes
        .lock()
        .expect("no worker panicked")
        .insert(fingerprint, outcome.clone());
    (outcome, false)
}

fn print_failures(title: &str, failures: &BTreeMap<String, (usize, String)>) {
    let total: usize = failures.values().map(|(count, _)| count).sum();
    println!("{title}: {total}");
    for (error, (count, example)) in failures {
        println!("  {count:>6}  {error}   e.g. {example}");
    }
}

/// One pass over the archive: builds the programs of `pass` and reports them. True when nothing failed.
fn run_pass(
    pass: Pass,
    args: &PipelinesArgs,
    store: &Store,
    env: &GameEnv,
    device: u64,
) -> Result<bool> {
    let run = Run {
        pass,
        store,
        env,
        last_save: Mutex::new(Instant::now()),
        device: outcome_device(pass, device),
        each: args.each,
        outcomes: Arc::new(Mutex::new(HashMap::new())),
        seen: Mutex::default(),
        batch: Mutex::default(),
        code_bases: Mutex::default(),
        saving: Mutex::default(),
        counts: Mutex::default(),
        errors: Mutex::default(),
    };
    let started = Instant::now();
    let selection = Selection {
        game: args.game.as_ref(),
        limit: args.limit,
        stage: match pass {
            Pass::Compute => Some("cs"),
            Pass::Graphics => args.stage.as_deref(),
        },
        name: args.name.as_deref(),
    };
    let worked = for_each_container(&selection, args.jobs, Partners::new, |partners, shader| {
        run.container(partners, shader)
    });
    run.flush();
    run.save_cache(true);
    worked?;

    let counts = run.counts.lock().expect("no worker panicked");
    println!(
        "{} pass",
        match pass {
            Pass::Compute => "compute",
            Pass::Graphics => "graphics",
        }
    );
    println!("containers: {}", counts.containers);
    println!(
        "programs: {} ({} repeated in other containers)",
        counts.programs, counts.repeated
    );
    println!("skipped, already stored and built: {}", counts.skipped);
    println!("translated: {}", counts.translated);
    println!(
        "pipelines built: {} ({} identical to an earlier one)",
        counts.pipelines, counts.shared
    );
    println!(
        "translating {:.1} s (slowest {:.1} s, {}), building {:.1} s (slowest {:.1} s, {}), summed over workers",
        counts.translating,
        counts.slowest_translation.0,
        counts.slowest_translation.1,
        counts.building,
        counts.slowest_build.0,
        counts.slowest_build.1
    );
    print_failures("translation failures", &counts.translation_failures);
    print_failures("pipeline failures", &counts.pipeline_failures);
    println!("took {:.1} s", started.elapsed().as_secs_f64());
    let errors = run.errors.lock().expect("no worker panicked");
    Ok(errors.is_empty()
        && counts.translation_failures.is_empty()
        && counts.pipeline_failures.is_empty())
}

/// Builds the pipelines the game drew with in earlier sessions into the cache, from the descriptions the game
/// created them with, so its next start finds them compiled. `--jobs` builds run at once, in batches; between
/// batches the shader libraries are let go and the cache is written.
fn used_pass(args: &PipelinesArgs, env: &GameEnv) -> Result<bool> {
    let used: HashSet<[u8; 32]> = std::fs::read(args.output.join("pipelines-used"))
        .unwrap_or_default()
        .chunks_exact(32)
        .map(|k| k.try_into().expect("32 bytes"))
        .collect();
    let seen =
        xbox_d3d12::assembly::pipelines::PipelinesSeen::beside(args.output.join("pipelines-seen"));
    let mut wanted: Vec<_> = xbox_d3d12::compile_queue::read_entries(&seen.path)
        .into_iter()
        .filter(|entry| used.contains(&entry.key))
        .collect();
    wanted.reverse();
    let mut kept = HashSet::new();
    wanted.retain(|entry| kept.insert(entry.key));
    wanted.reverse();
    if let Some(prefix) = &args.name {
        wanted.retain(|entry| key_hex(&entry.key).starts_with(prefix.as_str()));
    }
    if let Some(limit) = args.limit {
        wanted.truncate(limit);
    }
    // The largest programs spread through the run, one in every eight builds: last, a few of them left one worker
    // building alone for minutes; first, all at once, they took 30 GB and the machine with them.
    let size = |entry: &xbox_d3d12::compile_queue::SeenEntry| match entry.load(&*seen.bytecode) {
        Ok(xbox_d3d12::compile_queue::Pso::Graphics(desc)) => {
            desc.vs.0.len() + desc.ps.0.len() + desc.gs.0.len() + desc.ms.0.len()
        }
        Ok(xbox_d3d12::compile_queue::Pso::Compute(desc)) => desc.cs.0.len(),
        Err(_) => 0,
    };
    let mut sized: Vec<(usize, _)> = wanted.into_iter().map(|e| (size(&e), e)).collect();
    sized.sort_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
    let mut sized: std::collections::VecDeque<_> = sized.into_iter().map(|(_, e)| e).collect();
    let mut wanted = Vec::with_capacity(sized.len());
    while let Some(entry) = if wanted.len() % 8 == 0 {
        sized.pop_front()
    } else {
        sized.pop_back()
    } {
        wanted.push(entry);
    }
    println!(
        "{} pipelines the game drew with, {} of them described in the log",
        used.len(),
        wanted.len()
    );
    let quick = build_all(args, env, &seen, &wanted, Tier::Quick)?;
    // The game builds each pipeline quick and then again optimized, which took its optimizing threads minutes and
    // gigabytes a program; built here, the game takes them from the cache. `LEONIDA_PIPELINE_FAST=1` skips this.
    if Tier::configured() == Tier::Quick {
        return Ok(quick.failed.is_empty());
    }
    let worth: Vec<_> = wanted
        .iter()
        .filter(|entry| quick.small.contains(&entry.key))
        .cloned()
        .collect();
    let optimized = build_all(args, env, &seen, &worth, Tier::Optimized)?;
    Ok(quick.failed.is_empty() && optimized.failed.is_empty())
}

/// What a pass built.
struct PassResult {
    failed: HashSet<[u8; 32]>,
    /// Pipelines small enough for the game to build again optimized.
    small: HashSet<[u8; 32]>,
}

/// The largest pipeline, in SPIR-V words, the game builds again optimized.
const OPTIMIZE_WORDS: usize = 1 << 20;

/// Builds `wanted` at `tier` with `--jobs` workers on one queue, saving the cache now and then and at the end.
fn build_all(
    args: &PipelinesArgs,
    env: &GameEnv,
    seen: &xbox_d3d12::assembly::pipelines::PipelinesSeen,
    wanted: &[xbox_d3d12::compile_queue::SeenEntry],
    tier: Tier,
) -> Result<PassResult> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const GIB: u64 = 1 << 30;
    // What a build may take of memory: optimized builds of the larger programs took the driver gigabytes.
    let reserve = match tier {
        Tier::Quick => GIB / 4,
        _ => 3 * GIB,
    };
    let started = Instant::now();
    let total = wanted.len();
    println!("{tier:?}: {total} pipelines");
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let failed = Mutex::new(HashSet::new());
    let small = Mutex::new(HashSet::new());
    // A build starts only while the machine has room for it and for the others running: parallel driver builds
    // without such a check ran a PC out of memory.
    let running = AtomicUsize::new(0);
    // Counted by size: 24 of the largest programs admitted together at a quarter GiB each took the process to 37 GiB.
    let admit = |entry: &xbox_d3d12::compile_queue::SeenEntry| -> u64 {
        let weight = match tier {
            Tier::Quick => xbox_d3d12::compile_queue::build_weight(u64::from(entry.bytecode_len())),
            _ => reserve,
        };
        loop {
            let busy = running.load(Ordering::Acquire) as u64;
            let free = xbox_d3d12::compile_queue::free_ram();
            if busy == 0 || free >= 10 * GIB + busy + weight {
                running.fetch_add(weight as usize, Ordering::AcqRel);
                return weight;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    };
    let finish = |entry: &xbox_d3d12::compile_queue::SeenEntry, weight: u64| -> Result<()> {
        let one = Instant::now();
        let outcome = entry
            .load(&*seen.bytecode)
            .map_err(|e| e.to_string())
            .and_then(|pso| env.build_pso(&pso, tier).map_err(|e| e.to_string()));
        running.fetch_sub(weight as usize, Ordering::AcqRel);
        match outcome {
            Ok(words) => {
                if words <= OPTIMIZE_WORDS {
                    small.lock().expect("small").insert(entry.key);
                }
            }
            Err(e) => {
                println!("pipeline {}: {e}", key_hex(&entry.key));
                failed.lock().expect("failed").insert(entry.key);
            }
        }
        let count = done.fetch_add(1, Ordering::Relaxed) + 1;
        if args.each {
            println!(
                "{count}/{total} {} in {:.2} s",
                key_hex(&entry.key),
                one.elapsed().as_secs_f64()
            );
        }
        if count.is_multiple_of(32) || count == total {
            println!(
                "{tier:?} {count}/{total} done, {} failed, {:.0} s",
                failed.lock().expect("failed").len(),
                started.elapsed().as_secs_f64()
            );
        }
        Ok(())
    };
    let error = Mutex::new(None);
    let workers = args.jobs.max(1).min(total.max(1));
    let live = AtomicUsize::new(workers);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(entry) = wanted.get(i) else {
                        break;
                    };
                    let weight = admit(entry);
                    if let Err(e) = finish(entry, weight) {
                        *error.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(e);
                        break;
                    }
                }
                live.fetch_sub(1, Ordering::AcqRel);
            });
        }
        // Each save copies the whole cache, gigabytes of it, so a run saves every few minutes, once the queue is
        // empty, and at its end: saves made only as builds finished waited minutes behind one slow build and were
        // lost with the run when it was stopped.
        scope.spawn(|| {
            let mut saved = Instant::now();
            let mut emptied = false;
            while live.load(Ordering::Acquire) > 0 {
                std::thread::sleep(Duration::from_secs(1));
                let empty = next.load(Ordering::Relaxed) >= total;
                if saved.elapsed() >= SAVE_EVERY || (empty && !emptied) {
                    emptied |= empty;
                    if let Err(e) = env.save() {
                        println!("the pipeline cache could not be saved: {e}");
                    }
                    saved = Instant::now();
                }
            }
        });
    });
    if let Some(e) = error
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        return Err(e);
    }
    env.save()?;
    let failed = failed.into_inner().expect("failed");
    println!("{tier:?}: {} built, {} failed", total - failed.len(), failed.len());
    Ok(PassResult {
        failed,
        small: small.into_inner().expect("small"),
    })
}

pub fn pipelines_command(args: &PipelinesArgs) -> Result<ExitCode> {
    let cache_path = args.output.join(CACHE);
    let db_path = args.output.join(DATABASE);
    let store = Store::open(&db_path)
        .with_context(|| format!("opening {}", db_path.display()))?
        .with_overrides(args.overrides.clone());
    let started = Instant::now();
    let mut clean = true;
    xbox_d3d12::pipeline::shaders::set_disk_cache(args.output.join("translations"));
    if let Ok(game) =
        crate::game::resolve_game(args.game.as_ref(), &game_package::Manifest::builtin())
    {
        crate::game::place_driver_cache(&game);
    }
    let env = GameEnv::open(&cache_path)?;
    println!(
        "pipeline cache: {}",
        if env.loaded() {
            format!("{} KiB loaded", env.cache_size()? / 1024)
        } else {
            "none yet".to_string()
        }
    );
    let device = env.cache_id();
    if args.used {
        clean &= used_pass(args, &env)?;
    } else if args.stage.as_deref().is_none_or(|stage| stage == "cs") {
        clean &= run_pass(Pass::Compute, args, &store, &env, device)?;
    }
    if !args.used && args.stage.as_deref() != Some("cs") {
        clean &= run_pass(Pass::Graphics, args, &store, &env, device)?;
    }
    println!(
        "pipeline creation feedback: {}",
        env.creation_stats().describe()
    );
    println!(
        "database: {} programs; pipeline cache: {} KiB in {}",
        store.len()?,
        env.cache_size()? / 1024,
        cache_path.display()
    );
    println!("took {:.1} s", started.elapsed().as_secs_f64());
    Ok(if clean {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphics_outcomes_of_the_old_checking_device_are_not_reused() {
        let device = 0x1234_5678_9abc_def0;
        assert_eq!(outcome_device(Pass::Compute, device), device);
        assert_ne!(outcome_device(Pass::Graphics, device), device);
        assert_ne!(
            outcome_device(Pass::Graphics, device),
            outcome_device(Pass::Graphics, device + 1)
        );
    }
}
