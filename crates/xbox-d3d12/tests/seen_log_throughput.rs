//! What recording the pipelines a game creates costs: thousands of descriptions, each with shaders of its own,
//! into the log file and a shader folder.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use xbox_d3d12::compile_queue::{BytecodeStore, DirBytecode, Pso, SeenLog};
use xbox_d3d12::pipeline::{Bytecode, GraphicsPsoDesc};
use xbox_d3d12::root::RootSignature;
use xbox_d3d12::root::RootVersion;

const PIPELINES: u32 = 4000;

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp/seen-throughput")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn pipeline(seed: u32) -> Pso {
    let root = Arc::new(RootSignature {
        version: RootVersion::V1_1,
        parameters: Vec::new(),
        static_samplers: Vec::new(),
        flags: 0,
    });
    let mut desc = GraphicsPsoDesc::new(root);
    let shader = |salt: u32, len: usize| {
        let mut bytes = vec![0u8; len];
        for (i, chunk) in bytes.chunks_mut(4).enumerate() {
            let word = seed
                .wrapping_mul(2654435761)
                .wrapping_add(salt)
                .wrapping_add(i as u32);
            chunk.copy_from_slice(&word.to_le_bytes()[..chunk.len()]);
        }
        Bytecode(bytes)
    };
    desc.vs = shader(1, 6000);
    desc.ps = shader(2, 3000);
    desc.render_targets = vec![28];
    Pso::Graphics(Box::new(desc))
}

fn session(path: &Path, store: &Arc<DirBytecode>) -> (std::time::Duration, usize) {
    let log = SeenLog::open(path, store.clone(), 8).unwrap();
    let psos: Vec<Pso> = (0..PIPELINES).map(pipeline).collect();
    let start = Instant::now();
    let mut written = 0;
    for pso in &psos {
        written += usize::from(log.record(pso).unwrap());
    }
    log.flush().unwrap();
    (start.elapsed(), written)
}

#[test]
fn recording_thousands_of_pipelines_is_cheap_and_reads_back() {
    let dir = scratch("log");
    let path = dir.join("pipelines-seen");
    let store = Arc::new(DirBytecode::new(dir.join("pipelines-seen.shaders")));

    let (first, written) = session(&path, &store);
    println!(
        "first session, {PIPELINES} new pipelines with new shaders: {first:?} ({:.1} us each)",
        first.as_micros() as f64 / f64::from(PIPELINES)
    );
    assert_eq!(written, PIPELINES as usize);

    let (second, _) = session(&path, &store);
    println!(
        "second session, shaders already stored: {second:?} ({:.1} us each)",
        second.as_micros() as f64 / f64::from(PIPELINES)
    );

    let log = SeenLog::open(&path, store.clone(), 8).unwrap();
    assert_eq!(log.warm_list().len(), PIPELINES as usize);
    let probe = pipeline(1234);
    let entry = log
        .warm_list()
        .iter()
        .find(|e| e.key == probe.key())
        .unwrap();
    let Pso::Graphics(back) = entry.load(&*store).unwrap() else {
        panic!("graphics");
    };
    let Pso::Graphics(original) = probe else {
        panic!("graphics");
    };
    assert_eq!(back.vs.0, original.vs.0);
    assert!(store.get(&original.key()).is_none());
}
