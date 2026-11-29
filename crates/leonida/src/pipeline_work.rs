//! What `leonida shaders verify` and `leonida pipelines` share: carving containers out of shaders.rpf for a set
//! of workers, and building a translated program into a pipeline with the stages it needs beside it.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};

use anyhow::Result;
use gpu::{
    BindingKind, Check, FirstStage, Gpu, TextureFormat, VertexAttribute, VertexBuffer, VertexFormat,
};
use shader_container::{CarvedShader, Stage, carve};
use shader_ir::Function;
use shader_store::{Built, Source, translated_stage};
use shader_translate::images::{self, NUMBERS, Number, VIEWS};
use shader_translate::{
    EsOptions, FloatMode, GsInput, GsOptions, GsOutput, PUSH_WORDS, PixelOptions, VertexInput,
    VertexOptions,
};
use xbox_d3d12::pipeline::{GraphicsPsoDesc, GraphicsStages, InputElement, Link, TranslatedStage};
use xbox_d3d12::root::{RootSignature, RootVersion};

use crate::cmd_shaders::with_archive;

const ARRAY: u32 = 64;

/// The translator's descriptor set 1, with room for `ARRAY` textures and samplers of each kind.
fn bindings() -> Vec<(u32, BindingKind, u32)> {
    let mut list = vec![
        (images::TEXTURE_TABLE, BindingKind::Buffer, 1),
        (images::SAMPLER_TABLE, BindingKind::Buffer, 1),
        (images::FEEDBACK, BindingKind::Buffer, 1),
        (images::SAMPLERS, BindingKind::Samplers, ARRAY),
        (images::COMPARE_SAMPLERS, BindingKind::Samplers, ARRAY),
    ];
    for view in VIEWS {
        for number in NUMBERS {
            list.push((images::binding(view, number), BindingKind::Textures, ARRAY));
            list.push((
                images::storage_binding(view, number),
                BindingKind::StorageTextures,
                ARRAY,
            ));
        }
        for wide in [false, true] {
            list.push((
                images::atomic_binding(view, wide),
                BindingKind::StorageTextures,
                ARRAY,
            ));
        }
    }
    list
}

fn lifted(source: &str) -> Result<Function> {
    let code = rdna::assemble(source, true).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    Ok(shader_ir::lift(&code, false)?)
}

/// The stages a checked shader is built with: a fragment shader that does nothing, a vertex shader writing
/// every parameter location, and first halves writing items of each size.
pub struct Partners {
    fragment: Vec<u32>,
    vertex: Vec<u32>,
    first_halves: HashMap<u32, Vec<u32>>,
    geometries: HashMap<u32, Vec<u32>>,
}

impl Partners {
    pub fn new() -> Result<Partners> {
        let empty = PixelOptions {
            user_sgprs: 0,
            inputs: 0x2,
            outputs: Vec::new(),
            attribute_locations: Vec::new(),
            depth: None,
            float: FloatMode::default(),
        };
        let fragment = shader_translate::pixel(&lifted("s_endpgm")?, &empty)?;
        let mut source = String::from("v_mov_b32_e32 v1, 0\nexp pos0 v1, v1, v1, v1 done\n");
        for parameter in 0..32 {
            source += &format!("exp param{parameter} v1, v1, v1, v1\n");
        }
        source += "s_endpgm";
        let options = VertexOptions {
            user_sgprs: 0,
            inputs: Vec::new(),
            float: FloatMode::default(),
        };
        let vertex = shader_translate::vertex(&lifted(&source)?, &options)?;
        Ok(Partners {
            fragment,
            vertex,
            first_halves: HashMap::new(),
            geometries: HashMap::new(),
        })
    }

    /// A geometry shader that emits nothing, reading first-half items of `item_bytes`.
    fn geometry(&mut self, item_bytes: u32) -> Result<&[u32]> {
        if let Entry::Vacant(slot) = self.geometries.entry(item_bytes) {
            let options = GsOptions {
                user_sgprs: 0,
                input: GsInput::Triangles,
                item_bytes,
                output: GsOutput::TriangleStrip,
                max_vertices: 3,
                vertex_bytes: 16,
                position: None,
                float: FloatMode::default(),
            };
            slot.insert(shader_translate::gs(&lifted("s_endpgm")?, &options)?);
        }
        Ok(&self.geometries[&item_bytes])
    }

    fn first_half(&mut self, item_bytes: u32) -> Result<&[u32]> {
        if let Entry::Vacant(slot) = self.first_halves.entry(item_bytes) {
            let options = EsOptions {
                user_sgprs: 0,
                inputs: Vec::new(),
                item_bytes,
                float: FloatMode::default(),
            };
            slot.insert(shader_translate::es(&lifted("s_endpgm")?, &options)?);
        }
        Ok(&self.first_halves[&item_bytes])
    }
}

fn vertex_buffer(inputs: &[VertexInput]) -> VertexBuffer {
    VertexBuffer {
        data: Vec::new(),
        stride: 16,
        attributes: inputs
            .iter()
            .map(|input| VertexAttribute {
                location: u32::from(input.register),
                format: match input.number {
                    Number::Float => VertexFormat::Float32x4,
                    Number::Uint => VertexFormat::Uint32x4,
                    Number::Sint => VertexFormat::Sint32x4,
                },
                offset: 0,
            })
            .collect(),
    }
}

fn target_format(number: Number) -> TextureFormat {
    match number {
        Number::Float => TextureFormat::Rgba32Float,
        Number::Uint => TextureFormat::Rgba32Uint,
        Number::Sint => TextureFormat::Rgba32Sint,
    }
}

/// Builds the pipeline a translated shader belongs in, paired with `partners` where it needs other stages.
fn check(gpu: &Gpu, partners: &mut Partners, built: &Built) -> Result<()> {
    let bindings = bindings();
    let push = PUSH_WORDS * 4;
    let draw =
        |gpu: &Gpu, first: FirstStage<'_>, fragment: &[u32], targets: &[TextureFormat], depth| {
            let work = Check::Draw {
                first,
                fragment,
                targets,
                depth,
            };
            gpu.check(work, &bindings, push)
        };
    match built {
        Built::Compute(spirv) => gpu.check(
            Check::Compute {
                spirv,
                subgroup_size: Some(32),
            },
            &bindings,
            push,
        )?,
        Built::Pixel(spirv, options) => {
            let count = options
                .outputs
                .iter()
                .map(|o| o.target + 1)
                .max()
                .unwrap_or(0);
            let mut targets = vec![TextureFormat::Rgba32Float; usize::from(count)];
            for output in &options.outputs {
                targets[usize::from(output.target)] = target_format(output.number);
            }
            let depth = options.depth.map(|_| TextureFormat::Depth32Float);
            let first = FirstStage::Vertex {
                spirv: &partners.vertex,
                buffer: None,
                geometry: None,
            };
            draw(gpu, first, spirv, &targets, depth)?
        }
        Built::Vertex(spirv, options) => {
            let buffer = vertex_buffer(&options.inputs);
            let first = FirstStage::Vertex {
                spirv,
                buffer: Some(&buffer),
                geometry: None,
            };
            draw(gpu, first, &partners.fragment, &[], None)?
        }
        Built::FirstHalf(spirv, options) => {
            let buffer = vertex_buffer(&options.inputs);
            let first = FirstStage::Vertex {
                spirv,
                buffer: Some(&buffer),
                geometry: None,
            };
            draw(gpu, first, &partners.fragment, &[], None)?
        }
        Built::Mesh(spirv) => {
            let first = FirstStage::Mesh {
                spirv,
                groups: [1, 1, 1],
            };
            draw(gpu, first, &partners.fragment, &[], None)?
        }
        Built::Geometry(spirv, options) => {
            let fragment = partners.fragment.clone();
            let first_half = partners.first_half(options.item_bytes)?.to_vec();
            let first = FirstStage::Vertex {
                spirv: &first_half,
                buffer: None,
                geometry: Some(spirv),
            };
            draw(gpu, first, &fragment, &[], None)?
        }
    }
    Ok(())
}

/// How every distinct program built so far went, by fingerprint; shared by the workers.
pub type Outcomes = Arc<Mutex<HashMap<u64, Result<(), String>>>>;

/// Builds the pipeline for `built` unless an identical program was built before. The second value is true when an
/// earlier outcome was reused.
pub fn build_pipeline(
    gpu: &Gpu,
    partners: &mut Partners,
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
    let errors = gpu::validation_errors();
    let outcome = match check(gpu, partners, built) {
        Err(error) => Err(format!("{} pipeline: {error}", built.kind())),
        Ok(()) if gpu::validation_errors() > errors => {
            Err(format!("{} pipeline: validation errors", built.kind()))
        }
        Ok(()) => Ok(()),
    };
    outcomes
        .lock()
        .expect("no worker panicked")
        .insert(fingerprint, outcome.clone());
    (outcome, false)
}

/// Which containers of shaders.rpf to work on.
#[derive(Default)]
pub struct Selection<'a> {
    pub game: Option<&'a PathBuf>,
    pub limit: Option<usize>,
    /// ps, vs, gs, ms or cs.
    pub stage: Option<&'a str>,
    pub name: Option<&'a str>,
}

/// Carves the selected containers out of shaders.rpf and hands each to one of `workers` threads, each with a
/// state of its own from `make`. Returns the states when every container has been worked on.
pub fn for_each_container<W: Send>(
    selection: &Selection<'_>,
    workers: usize,
    make: impl Fn() -> Result<W> + Sync,
    work: impl Fn(&mut W, &CarvedShader) + Sync,
) -> Result<Vec<W>> {
    let workers = workers.max(1);
    let (sender, receiver) = mpsc::sync_channel::<CarvedShader>(4 * workers);
    let receiver = Arc::new(Mutex::new(receiver));
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let receiver = Arc::clone(&receiver);
                let (make, work) = (&make, &work);
                scope.spawn(move || -> Result<W> {
                    let mut state = make()?;
                    loop {
                        let next = receiver.lock().expect("no worker panicked").recv();
                        let Ok(shader) = next else {
                            return Ok(state);
                        };
                        work(&mut state, &shader);
                    }
                })
            })
            .collect();
        drop(receiver);
        let carved = with_archive(selection.game, |archive| {
            let mut sent = 0;
            carve(archive, |shader| {
                if selection.limit.is_some_and(|limit| sent >= limit) {
                    return ControlFlow::Break(());
                }
                let stage = shader.stage.map(|s| s.short_name());
                if selection.stage.is_some() && selection.stage != stage.as_deref() {
                    return ControlFlow::Continue(());
                }
                if selection
                    .name
                    .is_some_and(|name| !shader.name.contains(name))
                {
                    return ControlFlow::Continue(());
                }
                sent += 1;
                if sent % 2000 == 0 {
                    println!("progress: {sent} containers sent");
                }
                match sender.send(shader) {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(_) => ControlFlow::Break(()),
                }
            });
            Ok(())
        });
        drop(sender);
        let mut states = Vec::new();
        let mut failure = None;
        for handle in handles {
            match handle.join().expect("worker finished") {
                Ok(state) => states.push(state),
                Err(error) => failure = failure.or(Some(error)),
            }
        }
        carved?;
        match failure {
            Some(error) => Err(error),
            None => Ok(states),
        }
    })
}

/// A prebuilt graphics pipeline: the stages and the fixed state they are built with.
pub struct GraphicsBuild {
    pub stages: GraphicsStages,
    pub desc: GraphicsPsoDesc,
}

const DXGI_R32G32B32A32_FLOAT: u32 = 2;
const DXGI_R32G32B32A32_UINT: u32 = 3;
const DXGI_R32G32B32A32_SINT: u32 = 4;
const DXGI_D32_FLOAT: u32 = 40;

fn dxgi_of(number: Number) -> u32 {
    match number {
        Number::Float => DXGI_R32G32B32A32_FLOAT,
        Number::Uint => DXGI_R32G32B32A32_UINT,
        Number::Sint => DXGI_R32G32B32A32_SINT,
    }
}

/// A stage that does nothing, standing in for the stage a checked shader is paired with.
fn partner(stage: Stage, first_half: bool, spirv: &[u32]) -> Arc<TranslatedStage> {
    use sha2::{Digest, Sha256};
    let bytes: Vec<u8> = spirv.iter().flat_map(|w| w.to_le_bytes()).collect();
    Arc::new(TranslatedStage {
        stage,
        first_half,
        spirv: spirv.to_vec(),
        wave64: false,
        user_sgprs: 0,
        threads: None,
        interface: None,
        exports: Vec::new(),
        interpolants: Vec::new(),
        vertex_inputs: Vec::new(),
        outputs: Vec::new(),
        writes_depth: false,
        mesh: None,
        uses_code_base: false,
        code: Vec::new(),
        code_start: 0,
        hash: Sha256::digest(&bytes).into(),
    })
}

/// The input layout a vertex shader's fetched registers need: one element per register, named as the container's
/// input signature names it, appended to slot 0.
fn input_layout(source: &Source, inputs: &[VertexInput]) -> Vec<InputElement> {
    let Some(interface) = &source.interface else {
        return Vec::new();
    };
    let mut wanted: Vec<&VertexInput> = inputs.iter().collect();
    wanted.sort_by_key(|input| input.register);
    wanted
        .into_iter()
        .filter_map(|input| {
            let element = interface
                .inputs
                .iter()
                .find(|e| e.register == u32::from(input.register))?;
            Some(InputElement {
                semantic: element.semantic.clone(),
                semantic_index: element.semantic_index,
                format: dxgi_of(input.number),
                slot: 0,
                offset: 0xFFFF_FFFF,
                class: 0,
                step_rate: 0,
            })
        })
        .collect()
}

/// The `DXGI_FORMAT` of each render target a pixel shader writes, and of its depth target.
fn attachments(options: &PixelOptions) -> (Vec<u32>, u32) {
    let count = options
        .outputs
        .iter()
        .map(|o| usize::from(o.target) + 1)
        .max()
        .unwrap_or(0);
    let mut targets = vec![DXGI_R32G32B32A32_FLOAT; count];
    for output in &options.outputs {
        targets[usize::from(output.target)] = dxgi_of(output.number);
    }
    let depth = if options.depth.is_some() {
        DXGI_D32_FLOAT
    } else {
        0
    };
    (targets, depth)
}

/// The graphics pipeline `built`, translated from `source`, belongs in: the stage itself as the game's shader source
/// hands it out, the stages it is paired with where it needs others, and an empty root signature.
pub fn graphics_build(
    partners: &mut Partners,
    source: &Source,
    built: &Built,
) -> Result<GraphicsBuild, String> {
    let fail = |e: &dyn std::fmt::Display| e.to_string();
    let first_half = matches!(built, Built::FirstHalf(..));
    let link = Link {
        previous: None,
        first_half,
    };
    let stage = translated_stage(source, built.clone(), false, &link)
        .map(Arc::new)
        .map_err(|e| fail(&e))?;
    let fragment = partner(Stage::Pixel, false, &partners.fragment);
    let mut desc = GraphicsPsoDesc::new(Arc::new(RootSignature {
        version: RootVersion::V1_1,
        parameters: Vec::new(),
        static_samplers: Vec::new(),
        flags: 0,
    }));
    let stages = match built {
        Built::Compute(_) => return Err("a compute program has no graphics pipeline".into()),
        Built::Pixel(_, options) => {
            (desc.render_targets, desc.depth_format) = attachments(options);
            GraphicsStages {
                first: partner(Stage::Vertex, false, &partners.vertex),
                geometry: None,
                pixel: Some(stage),
            }
        }
        Built::Vertex(_, options) => {
            desc.input_layout = input_layout(source, &options.inputs);
            GraphicsStages {
                first: stage,
                geometry: None,
                pixel: Some(fragment),
            }
        }
        Built::FirstHalf(_, options) => {
            desc.input_layout = input_layout(source, &options.inputs);
            let spirv = partners
                .geometry(options.item_bytes)
                .map_err(|e| fail(&e))?;
            GraphicsStages {
                first: stage,
                geometry: Some(partner(Stage::Geometry, false, spirv)),
                pixel: Some(fragment),
            }
        }
        Built::Mesh(_) => GraphicsStages {
            first: stage,
            geometry: None,
            pixel: Some(fragment),
        },
        Built::Geometry(_, options) => {
            let spirv = partners
                .first_half(options.item_bytes)
                .map_err(|e| fail(&e))?;
            GraphicsStages {
                first: partner(Stage::Vertex, true, spirv),
                geometry: Some(stage),
                pixel: Some(fragment),
            }
        }
    };
    Ok(GraphicsBuild { stages, desc })
}

#[cfg(test)]
mod tests {
    use shader_container::testutil::fssm;
    use shader_container::{Interface, SignatureElement};
    use shader_store::Role;
    use shader_translate::{DepthOutput, GsInput, GsOutput, PixelOutput};

    use super::*;

    fn element(semantic: &str, register: u32) -> SignatureElement {
        SignatureElement {
            stream: 0,
            semantic: semantic.into(),
            semantic_index: 0,
            system_value: 0,
            component_type: 3,
            register,
            mask: 0xF,
            rw_mask: 0xF,
            min_precision: 0,
        }
    }

    fn source(stage: Stage, inputs: Vec<SignatureElement>) -> Source {
        Source {
            stage: Some(stage),
            role: Role::Main,
            fssm: fssm(true, &[0; 100]),
            interface: Some(Interface {
                inputs,
                outputs: Vec::new(),
                pipeline: None,
            }),
        }
    }

    fn vertex_options(inputs: Vec<VertexInput>) -> VertexOptions {
        VertexOptions {
            user_sgprs: 0,
            inputs,
            float: FloatMode::default(),
        }
    }

    #[test]
    fn a_vertex_shader_is_built_with_the_containers_input_layout_beside_a_fragment_partner() {
        let mut partners = Partners::new().unwrap();
        let source = source(
            Stage::Vertex,
            vec![element("POSITION", 0), element("TEXCOORD", 1)],
        );
        let inputs = vec![
            VertexInput {
                register: 1,
                number: Number::Uint,
            },
            VertexInput {
                register: 0,
                number: Number::Float,
            },
        ];
        let built = Built::Vertex(vec![1, 2, 3], vertex_options(inputs));
        let build = graphics_build(&mut partners, &source, &built).unwrap();
        assert_eq!(build.stages.first.stage, Stage::Vertex);
        assert!(!build.stages.first.first_half);
        assert_eq!(build.stages.first.spirv, vec![1, 2, 3]);
        assert!(build.stages.geometry.is_none());
        assert_eq!(build.stages.pixel.as_ref().unwrap().stage, Stage::Pixel);
        let layout: Vec<_> = build
            .desc
            .input_layout
            .iter()
            .map(|e| (e.semantic.as_str(), e.format, e.slot, e.offset))
            .collect();
        assert_eq!(
            layout,
            [
                ("POSITION", DXGI_R32G32B32A32_FLOAT, 0, 0xFFFF_FFFF),
                ("TEXCOORD", DXGI_R32G32B32A32_UINT, 0, 0xFFFF_FFFF)
            ]
        );
        assert!(build.desc.render_targets.is_empty());
        assert_eq!(build.desc.depth_format, 0);
    }

    #[test]
    fn a_register_the_signature_does_not_name_has_no_layout_element() {
        let mut partners = Partners::new().unwrap();
        let source = source(Stage::Vertex, vec![element("POSITION", 0)]);
        let inputs = vec![
            VertexInput {
                register: 0,
                number: Number::Float,
            },
            VertexInput {
                register: 5,
                number: Number::Float,
            },
        ];
        let built = Built::Vertex(vec![1], vertex_options(inputs));
        let build = graphics_build(&mut partners, &source, &built).unwrap();
        assert_eq!(build.desc.input_layout.len(), 1);
    }

    #[test]
    fn a_pixel_shader_is_built_with_the_targets_it_writes() {
        let mut partners = Partners::new().unwrap();
        let source = source(Stage::Pixel, Vec::new());
        let options = PixelOptions {
            user_sgprs: 0,
            inputs: 0x2,
            outputs: vec![PixelOutput {
                target: 2,
                number: Number::Sint,
            }],
            attribute_locations: Vec::new(),
            depth: Some(DepthOutput::Any),
            float: FloatMode::default(),
        };
        let built = Built::Pixel(vec![9], options);
        let build = graphics_build(&mut partners, &source, &built).unwrap();
        assert_eq!(build.stages.first.stage, Stage::Vertex);
        assert_eq!(build.stages.pixel.as_ref().unwrap().spirv, vec![9]);
        assert_eq!(
            build.desc.render_targets,
            [
                DXGI_R32G32B32A32_FLOAT,
                DXGI_R32G32B32A32_FLOAT,
                DXGI_R32G32B32A32_SINT
            ]
        );
        assert_eq!(build.desc.depth_format, DXGI_D32_FLOAT);
    }

    #[test]
    fn a_first_half_gets_a_geometry_stage_and_a_geometry_shader_a_first_half() {
        let mut partners = Partners::new().unwrap();
        let half = Built::FirstHalf(
            vec![4],
            EsOptions {
                user_sgprs: 0,
                inputs: Vec::new(),
                item_bytes: 32,
                float: FloatMode::default(),
            },
        );
        let build =
            graphics_build(&mut partners, &source(Stage::Vertex, Vec::new()), &half).unwrap();
        assert!(build.stages.first.first_half);
        assert_eq!(
            build.stages.geometry.as_ref().unwrap().stage,
            Stage::Geometry
        );

        let geometry = Built::Geometry(
            vec![5],
            shader_translate::GsOptions {
                user_sgprs: 0,
                input: GsInput::Triangles,
                item_bytes: 32,
                output: GsOutput::TriangleStrip,
                max_vertices: 3,
                vertex_bytes: 16,
                position: None,
                float: FloatMode::default(),
            },
        );
        let build = graphics_build(
            &mut partners,
            &source(Stage::Geometry, Vec::new()),
            &geometry,
        )
        .unwrap();
        assert!(build.stages.first.first_half);
        assert_eq!(build.stages.first.stage, Stage::Vertex);
        assert_eq!(build.stages.geometry.as_ref().unwrap().spirv, vec![5]);
        assert!(build.stages.pixel.is_some());
    }

    #[test]
    fn a_compute_program_has_no_graphics_pipeline() {
        let mut partners = Partners::new().unwrap();
        let source = source(Stage::Compute, Vec::new());
        let result = graphics_build(&mut partners, &source, &Built::Compute(vec![1]));
        assert!(result.is_err());
    }
}
