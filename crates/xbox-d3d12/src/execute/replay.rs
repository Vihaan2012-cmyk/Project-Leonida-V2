//! Plays a recorded command stream onto a Vulkan command buffer.
//!
//! State a command list sets (root arguments, pipeline, viewports, targets) is kept here and applied when a draw
//! or dispatch needs it, and only where it differs from what the command buffer already holds:
//! - pipelines bind lazily, and the push-constant range is rewritten only in the words that changed;
//! - viewports, scissors, blend factor, stencil reference, topology, vertex and index buffers are set once per
//!   change, not once per draw;
//! - a dynamic-rendering scope opens at the first draw after the targets changed, takes clears that came right
//!   after the targets as its load operations, and closes only before something that cannot run inside one;
//! - barriers of consecutive commands are recorded in one call.

mod draw;
mod plan;
mod rendering;
mod util;

use std::sync::Arc;

use ash::vk;

use super::barrier;
use super::command::*;
use super::state::{PushShadow, PushTrace, VertexBinder};
use super::{ReplayError, VkContext};
use crate::pipeline::state::dxgi_to_vk;
use crate::pipeline::{Pipeline, PipelineKind};
use crate::root::{HeapBases, RootArgument, RootArguments, RootSignature};
use plan::Plan;
use util::{buffer_image_region, extent3, layers_of, offset3};

/// The arena: one buffer whose offsets are console VAs, and its device address (the heap base shaders add).
#[derive(Debug, Clone, Copy)]
pub struct Arena {
    pub buffer: vk::Buffer,
    pub device_address: u64,
}

/// Somewhere to put a root signature's spill array for the length of the submission.
pub trait SpillAllocator {
    /// Copies `bytes` into the arena and returns the console VA of the copy.
    fn store(&mut self, bytes: &[u8]) -> Option<u64>;
}

pub struct ReplayEnv<'a> {
    pub arena: Arena,
    /// The pipeline layout all pipelines share (`PipelineEnv::layout`).
    pub layout: vk::PipelineLayout,
    /// The image descriptor set, bound as set 1.
    pub bindless: Option<vk::DescriptorSet>,
    pub spill: Option<&'a mut dyn SpillAllocator>,
}

/// How many Vulkan calls of each kind the replay made, for the ones the replay tries to keep rare.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReplayStats {
    pub pipeline_binds: u32,
    pub push_calls: u32,
    pub push_words: u32,
    pub viewport_sets: u32,
    pub scissor_sets: u32,
    pub blend_sets: u32,
    pub stencil_sets: u32,
    pub depth_bounds_sets: u32,
    pub topology_sets: u32,
    pub vertex_binds: u32,
    pub index_binds: u32,
    pub rendering_scopes: u32,
    pub barrier_calls: u32,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReplayReport {
    pub draws: u32,
    pub dispatches: u32,
    pub copies: u32,
    pub barriers: u32,
    pub stats: ReplayStats,
    /// What was approximated or skipped.
    pub notes: Vec<String>,
}

/// What `Replayer::record_chunked` ends with: the command buffer it was recording into when it stopped, which
/// can be a later one than it started with, and how it went.
pub struct Chunked {
    pub cb: vk::CommandBuffer,
    pub result: Result<ReplayReport, ReplayError>,
}

/// The most commands one chunk of `record_chunked` grows to.
const MAX_CHUNK: usize = 1 << 16;

pub(crate) const PUSH_WORDS: usize = shader_translate::PUSH_WORDS as usize;

struct Bound {
    root: Option<Arc<RootSignature>>,
    args: RootArguments,
    pipeline: Option<Arc<Pipeline>>,
    handle: vk::Pipeline,
    /// The push block these arguments and this pipeline make; stale when `block_valid` is false.
    block: [u32; PUSH_WORDS],
    block_valid: bool,
    /// The block changed since it was last compared with what the command buffer holds.
    block_changed: bool,
    /// Where the arguments land for the bound pipeline, when a change can be patched into the block.
    plan: Plan,
    plan_ok: bool,
    bindless: bool,
}

impl Bound {
    fn new() -> Bound {
        Bound {
            root: None,
            args: RootArguments::default(),
            pipeline: None,
            handle: vk::Pipeline::null(),
            block: [0; PUSH_WORDS],
            block_valid: false,
            block_changed: false,
            plan: Plan::default(),
            plan_ok: false,
            bindless: false,
        }
    }

    /// An argument changed: patch it into the block, or have the block packed again.
    fn argument_changed(&mut self, param: u32) -> Result<(), ReplayError> {
        if !self.block_valid {
            return Ok(());
        }
        if self.plan_ok {
            self.plan
                .patch(&mut self.block[..], param, self.args.get(param))?;
            self.block_changed = true;
        } else {
            self.block_valid = false;
        }
        Ok(())
    }
}

/// Dynamic state the list set that the command buffer does not hold yet.
#[derive(Default)]
struct DynamicDirty {
    viewport: bool,
    scissor: bool,
    blend: bool,
    stencil: bool,
    depth_bounds: bool,
}

impl DynamicDirty {
    fn all() -> DynamicDirty {
        DynamicDirty {
            viewport: true,
            scissor: true,
            blend: true,
            stencil: true,
            depth_bounds: true,
        }
    }

    fn any(&self) -> bool {
        self.viewport || self.scissor || self.blend || self.stencil || self.depth_bounds
    }
}

/// Clears that came right after the targets were set, which become load operations of the scope that opens.
#[derive(Default)]
struct PendingClears {
    colors: [Option<[f32; 4]>; 8],
    depth: Option<f32>,
    stencil: Option<u8>,
    any: bool,
}

pub struct Replayer<'a> {
    ctx: &'a VkContext,
    env: ReplayEnv<'a>,
    cb: vk::CommandBuffer,
    report: ReplayReport,
    graphics: Bound,
    compute: Bound,
    /// Push constants are one range for both bind points; this is what the command buffer holds, and which bind
    /// point's block it was last made equal to.
    pushed: PushShadow<PUSH_WORDS>,
    pushed_by: Option<BindPoint>,
    /// The pushes since the push constants were last in doubt, for `LEONIDA_PUSH_CHECK`.
    push_trace: PushTrace,
    heaps: HeapBases,
    viewports: Viewports,
    scissors: Rects,
    blend_factor: [f32; 4],
    stencil_ref: u32,
    depth_bounds: [f32; 2],
    topology: Option<u32>,
    dirty: DynamicDirty,
    /// The topology the command buffer holds; `None` when the bound pipeline does not take it dynamically.
    topology_applied: Option<vk::PrimitiveTopology>,
    /// The polygon mode the command buffer holds, as `topology_applied`.
    polygon_applied: Option<vk::PolygonMode>,
    vertex: VertexBinder,
    index: Option<IndexBufferView>,
    index_applied: Option<(u64, vk::IndexType)>,
    colors: ColorTargets,
    depth: Option<TargetView>,
    rendering: bool,
    clears: PendingClears,
    barriers: barrier::Batch,
}

impl<'a> Replayer<'a> {
    pub fn new(ctx: &'a VkContext, env: ReplayEnv<'a>, cb: vk::CommandBuffer) -> Replayer<'a> {
        Replayer {
            ctx,
            env,
            cb,
            report: ReplayReport::default(),
            graphics: Bound::new(),
            compute: Bound::new(),
            pushed: PushShadow::default(),
            pushed_by: None,
            push_trace: PushTrace::default(),
            heaps: HeapBases::default(),
            viewports: Viewports::new(),
            scissors: Rects::new(),
            blend_factor: [1.0; 4],
            stencil_ref: 0,
            depth_bounds: [0.0, 1.0],
            topology: None,
            dirty: DynamicDirty::all(),
            topology_applied: None,
            polygon_applied: None,
            vertex: VertexBinder::default(),
            index: None,
            index_applied: None,
            colors: ColorTargets::new(),
            depth: None,
            rendering: false,
            clears: PendingClears::default(),
            barriers: barrier::Batch::default(),
        }
    }

    fn note(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !self.report.notes.contains(&text) {
            self.report.notes.push(text);
        }
    }

    /// Records every command into the command buffer, which must be recording and outside a rendering scope.
    /// Returns what was done.
    pub fn record(mut self, commands: &[Command]) -> Result<ReplayReport, ReplayError> {
        for command in commands {
            if !command.is_lazy() {
                self.flush_barriers();
            }
            self.command(command)?;
        }
        self.flush_barriers();
        self.end_rendering();
        Ok(self.report)
    }

    /// As `record`, handing the command buffer on when it has taken `first` commands, then twice as many, and so
    /// on, at the next barrier or change of targets: `next` gets the buffer to finish (and submit, so the GPU
    /// starts on it while the rest is recorded) and returns the one to go on with. The state the old buffer held
    /// is forgotten, so what the new one needs is set again.
    pub fn record_chunked(
        mut self,
        commands: &[Command],
        first: usize,
        next: &mut dyn FnMut(vk::CommandBuffer) -> Result<vk::CommandBuffer, ReplayError>,
    ) -> Chunked {
        let (mut every, mut since) = (first.max(1), 0usize);
        for command in commands {
            if !command.is_lazy() {
                self.flush_barriers();
            }
            if since >= every
                && matches!(
                    command,
                    Command::Barriers(_) | Command::SetRenderTargets { .. }
                )
            {
                self.flush_barriers();
                self.end_rendering();
                match next(self.cb) {
                    Ok(cb) => {
                        self.cb = cb;
                        self.forget_applied();
                        since = 0;
                        every = (every * 2).min(MAX_CHUNK);
                    }
                    Err(e) => {
                        return Chunked {
                            cb: self.cb,
                            result: Err(e),
                        };
                    }
                }
            }
            if let Err(e) = self.command(command) {
                return Chunked {
                    cb: self.cb,
                    result: Err(e),
                };
            }
            since += 1;
        }
        self.flush_barriers();
        self.end_rendering();
        Chunked {
            cb: self.cb,
            result: Ok(self.report),
        }
    }

    /// A new command buffer holds no state: bind, push and set everything again at the next draw.
    fn forget_applied(&mut self) {
        for bound in [&mut self.graphics, &mut self.compute] {
            bound.handle = vk::Pipeline::null();
            bound.bindless = false;
        }
        self.pushed = PushShadow::default();
        self.pushed_by = None;
        self.push_trace.forget();
        self.dirty = DynamicDirty::all();
        self.topology_applied = None;
        self.polygon_applied = None;
        self.vertex.invalidate();
        self.index_applied = None;
    }

    fn flush_barriers(&mut self) {
        // SAFETY: `cb` is recording and outside a rendering scope: a scope never opens with barriers gathered.
        if unsafe { self.barriers.flush(&self.ctx.device, self.cb) } {
            self.report.stats.barrier_calls += 1;
        }
    }

    fn bound(&mut self, bind: BindPoint) -> &mut Bound {
        match bind {
            BindPoint::Graphics => &mut self.graphics,
            BindPoint::Compute => &mut self.compute,
        }
    }

    fn command(&mut self, command: &Command) -> Result<(), ReplayError> {
        if super::checkpoints::enabled() && !command.is_lazy() {
            let label = self.timer_label(command);
            super::checkpoints::mark(self.cb, || label);
        }
        if !super::gpu_timer::armed() || command.is_lazy() {
            return self.command_untimed(command);
        }
        let ctx = self.ctx;
        let label = self.timer_label(command);
        let at = super::gpu_timer::begin(&ctx.device, self.cb, || label);
        let result = self.command_untimed(command);
        super::gpu_timer::end(&ctx.device, self.cb, at);
        result
    }

    /// Copies the depth of `src` into `dst` when their formats differ, which `vkCmdCopyImage` does not allow
    /// between depth formats (the driver wrote a D32S8 depth target's eight-byte texels into a D32 image past its
    /// end, and the device was lost): through the scratch buffer, the depth aspect out and back in. Only for two
    /// 32-bit float depths, whose buffer layouts match; others are left out.
    fn copy_depth(
        &mut self,
        src: &super::command::ImageRef,
        src_sub: super::command::Subresource,
        dst: &super::command::ImageRef,
        dst_sub: super::command::Subresource,
        region: &super::command::TexelBox,
        at: [u32; 3],
    ) {
        let float_depth =
            |f: vk::Format| matches!(f, vk::Format::D32_SFLOAT | vk::Format::D32_SFLOAT_S8_UINT);
        let bytes = u64::from(region.size[0])
            * u64::from(region.size[1])
            * u64::from(region.size[2].max(1))
            * 4;
        let buffer = super::scratch::buffer(self.ctx);
        let (Some(buffer), true, true) = (
            buffer,
            float_depth(src.format) && float_depth(dst.format),
            bytes <= super::scratch::SIZE,
        ) else {
            self.note(format!(
                "a copy from {:?} to {:?} was left out: Vulkan copies neither directly",
                src.format, dst.format
            ));
            return;
        };
        let layers = |sub: super::command::Subresource| {
            vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::DEPTH)
                .mip_level(sub.mip)
                .base_array_layer(sub.layer)
                .layer_count(1)
        };
        let out = vk::BufferImageCopy::default()
            .image_subresource(layers(src_sub))
            .image_offset(offset3(region.origin))
            .image_extent(extent3(region.size));
        let back = vk::BufferImageCopy::default()
            .image_subresource(layers(dst_sub))
            .image_offset(offset3(at))
            .image_extent(extent3(region.size));
        let transfer = vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::ALL_TRANSFER)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE | vk::AccessFlags2::TRANSFER_READ)
            .dst_stage_mask(vk::PipelineStageFlags2::ALL_TRANSFER)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE | vk::AccessFlags2::TRANSFER_READ);
        let barriers = [transfer];
        let dependency = vk::DependencyInfo::default().memory_barriers(&barriers);
        let (d, cb) = (&self.ctx.device, self.cb);
        // SAFETY: the images are in TRANSFER_SRC/DST by the barriers before; the scratch buffer holds `bytes`, and
        // the barriers order this copy after the last one through it and the read after the write.
        unsafe {
            d.cmd_pipeline_barrier2(cb, &dependency);
            d.cmd_copy_image_to_buffer(
                cb,
                src.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                buffer,
                &[out],
            );
            d.cmd_pipeline_barrier2(cb, &dependency);
            d.cmd_copy_buffer_to_image(
                cb,
                buffer,
                dst.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[back],
            );
        }
        self.report.copies += 1;
    }

    /// What `LEONIDA_GPU_PROFILE` files a command's time under: the pipeline of a draw or dispatch, else the kind
    /// of command.
    fn timer_label(&self, command: &Command) -> String {
        let key = |b: &Bound| {
            b.pipeline.as_ref().map_or_else(
                || "none".to_string(),
                |p| p.key[..4].iter().map(|x| format!("{x:02x}")).collect(),
            )
        };
        match command {
            Command::Draw { .. } | Command::DrawIndexed { .. } | Command::DispatchMesh(_) => {
                format!("draw {}", key(&self.graphics))
            }
            Command::Dispatch(_) => format!("dispatch {}", key(&self.compute)),
            Command::ClearDepthStencil { view, .. } | Command::ClearRenderTarget { view, .. } => {
                let kind = if matches!(command, Command::ClearDepthStencil { .. }) {
                    "ClearDepthStencil"
                } else {
                    "ClearRenderTarget"
                };
                let mut views = vec![("cleared", view.view, view.format, view.extent)];
                for c in &self.colors {
                    views.push(("bound color", c.view, c.format, c.extent));
                }
                if let Some(d) = &self.depth {
                    views.push(("bound depth", d.view, d.format, d.extent));
                }
                super::checkpoints::target_label(kind, &views)
            }
            Command::SetRenderTargets { colors, depth } => {
                let mut views: Vec<_> = colors
                    .iter()
                    .map(|c| ("color", c.view, c.format, c.extent))
                    .collect();
                if let Some(d) = depth {
                    views.push(("depth", d.view, d.format, d.extent));
                }
                super::checkpoints::target_label("SetRenderTargets", &views)
            }
            Command::CopyImage(copy) => {
                let image = |i: &super::command::ImageRef| {
                    use ash::vk::Handle;
                    format!(
                        "{:#x} {}x{} {:?}",
                        i.image.as_raw(),
                        i.extent[0],
                        i.extent[1],
                        i.format
                    )
                };
                format!(
                    "CopyImage to {} from {}",
                    image(&copy.dst),
                    image(&copy.src)
                )
            }
            Command::ExecuteIndirect { kind, .. } => format!(
                "indirect {kind:?} {} {}",
                key(&self.graphics),
                key(&self.compute)
            ),
            other => format!("{other:?}")
                .split(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or("command")
                .to_string(),
        }
    }

    fn command_untimed(&mut self, command: &Command) -> Result<(), ReplayError> {
        let d = &self.ctx.device;
        let cb = self.cb;
        match command {
            Command::SetRootSignature { bind, root } => {
                let bound = self.bound(*bind);
                if !bound.root.as_ref().is_some_and(|r| Arc::ptr_eq(r, root)) {
                    let old = std::mem::replace(&mut bound.args, RootArguments::new(root));
                    bound.args.carry_from(&old);
                    bound.root = Some(root.clone());
                    bound.block_valid = false;
                }
            }
            Command::SetPipeline(pipeline) => {
                let bind = if pipeline.kind == PipelineKind::Compute {
                    BindPoint::Compute
                } else {
                    BindPoint::Graphics
                };
                let bound = self.bound(bind);
                if !bound
                    .pipeline
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(p, pipeline))
                {
                    bound.pipeline = Some(pipeline.clone());
                    bound.block_valid = false;
                }
            }
            Command::SetRootConstants {
                bind,
                param,
                first,
                values,
            } => {
                let bound = self.bound(*bind);
                let end = *first as usize + values.len();
                let same = matches!(
                    bound.args.get(*param),
                    Some(RootArgument::Constants(list))
                        if list.get(*first as usize..end) == Some(values.as_slice())
                );
                if !same {
                    bound.args.set_constants(*param, *first, values)?;
                    bound.argument_changed(*param)?;
                }
            }
            Command::SetRootView { bind, param, va } => {
                let bound = self.bound(*bind);
                if bound.args.get(*param) != Some(&RootArgument::View(*va)) {
                    bound.args.set_view(*param, *va)?;
                    bound.argument_changed(*param)?;
                }
            }
            Command::SetRootTable {
                bind,
                param,
                handle,
            } => {
                let bound = self.bound(*bind);
                if bound.args.get(*param) != Some(&RootArgument::Table(*handle)) {
                    bound.args.set_table(*param, *handle)?;
                    bound.argument_changed(*param)?;
                }
            }
            Command::SetDescriptorHeaps(bases) => {
                if self.heaps != *bases {
                    self.heaps = *bases;
                    self.graphics.block_valid = false;
                    self.compute.block_valid = false;
                }
            }
            Command::SetViewports(list) => {
                if self.viewports != *list {
                    self.viewports.clear();
                    self.viewports.extend_from_slice(list);
                    self.dirty.viewport = true;
                }
            }
            Command::SetScissors(list) => {
                if self.scissors != *list {
                    self.scissors.clear();
                    self.scissors.extend_from_slice(list);
                    self.dirty.scissor = true;
                }
            }
            Command::SetBlendFactor(factor) => {
                if self.blend_factor != *factor {
                    self.blend_factor = *factor;
                    self.dirty.blend = true;
                }
            }
            Command::SetStencilRef(value) => {
                if self.stencil_ref != *value {
                    self.stencil_ref = *value;
                    self.dirty.stencil = true;
                }
            }
            Command::SetDepthBounds { min, max } => {
                let bounds = [min.clamp(0.0, 1.0), max.clamp(0.0, 1.0)];
                if self.depth_bounds != bounds {
                    self.depth_bounds = bounds;
                    self.dirty.depth_bounds = true;
                }
            }
            Command::SetTopology(value) => self.topology = Some(*value),
            Command::SetVertexBuffers { start, views } => {
                if self.vertex.set(*start, views) {
                    self.note("vertex buffers past slot 31 are ignored");
                }
            }
            Command::SetIndexBuffer(view) => self.index = *view,
            Command::SetRenderTargets { colors, depth } => {
                if self.colors != *colors || self.depth != *depth {
                    self.end_rendering();
                    self.colors.clear();
                    self.colors.extend_from_slice(colors);
                    self.depth = *depth;
                    self.dirty.viewport |= self.viewports.is_empty();
                    self.dirty.scissor |= self.scissors.is_empty();
                }
            }
            Command::ClearRenderTarget { view, color, rects } => {
                self.clear_target(*view, Some(*color), None, rects)
            }
            Command::ClearDepthStencil {
                view,
                depth,
                stencil,
                rects,
            } => self.clear_target(*view, None, Some((*depth, *stencil)), rects),
            Command::FillBuffer { va, bytes, value } => {
                self.end_rendering();
                // SAFETY: `cb` is recording and the arena buffer outlives the list.
                unsafe { d.cmd_fill_buffer(cb, self.env.arena.buffer, *va, *bytes, *value) };
                self.report.copies += 1;
            }
            Command::ClearImage {
                image,
                color,
                float,
            } => {
                self.end_rendering();
                let value = if *float {
                    vk::ClearColorValue {
                        float32: color.map(f32::from_bits),
                    }
                } else {
                    vk::ClearColorValue { uint32: *color }
                };
                let range = vk::ImageSubresourceRange::default()
                    .aspect_mask(image.aspect)
                    .level_count(vk::REMAINING_MIP_LEVELS)
                    .layer_count(vk::REMAINING_ARRAY_LAYERS);
                // SAFETY: `cb` is recording; the image is in the GENERAL layout by the barrier before.
                unsafe {
                    d.cmd_clear_color_image(
                        cb,
                        image.image,
                        vk::ImageLayout::GENERAL,
                        &value,
                        &[range],
                    )
                };
                self.report.copies += 1;
            }
            Command::Draw {
                vertices,
                instances,
                first_vertex,
                first_instance,
            } => {
                self.prepare_draw(false)?;
                // SAFETY: state for the draw was applied by `prepare_draw`.
                unsafe { d.cmd_draw(cb, *vertices, *instances, *first_vertex, *first_instance) };
                self.report.draws += 1;
            }
            Command::DrawIndexed {
                indices,
                instances,
                first_index,
                base_vertex,
                first_instance,
            } => {
                self.prepare_draw(true)?;
                // SAFETY: as above.
                unsafe {
                    d.cmd_draw_indexed(
                        cb,
                        *indices,
                        *instances,
                        *first_index,
                        *base_vertex,
                        *first_instance,
                    )
                };
                self.report.draws += 1;
            }
            Command::Dispatch(groups) => {
                self.prepare_dispatch()?;
                // SAFETY: the compute pipeline and its push block are bound.
                unsafe { d.cmd_dispatch(cb, groups[0], groups[1], groups[2]) };
                self.report.dispatches += 1;
            }
            Command::DispatchMesh(groups) => {
                let Some(mesh) = &self.ctx.mesh else {
                    self.note("DispatchMesh on a GPU without mesh shaders");
                    return Ok(());
                };
                // The same limits the indirect records are clamped to: past them the launch is invalid and the
                // device may be lost.
                let [x, y, z] = groups.map(|g| g.min(65_535));
                if x == 0 || y == 0 || z == 0 {
                    return Ok(());
                }
                if u64::from(x) * u64::from(y) * u64::from(z) > 4_194_304 {
                    self.note("a DispatchMesh past the device's group limit is left out");
                    return Ok(());
                }
                self.prepare_draw(false)?;
                // SAFETY: a mesh pipeline is bound and rendering is open.
                unsafe { mesh.cmd_draw_mesh_tasks(cb, x, y, z) };
                self.report.draws += 1;
            }
            Command::ExecuteIndirect {
                kind,
                max_count,
                args,
                stride,
                count,
            } => self.indirect(*kind, *max_count, *args, *stride, *count)?,
            Command::CopyBuffer { dst, src, bytes } => {
                self.end_rendering();
                let region = vk::BufferCopy::default()
                    .src_offset(*src)
                    .dst_offset(*dst)
                    .size(*bytes);
                let buffer = self.env.arena.buffer;
                // SAFETY: `cb` is recording and the regions are in the arena.
                unsafe { d.cmd_copy_buffer(cb, buffer, buffer, &[region]) };
                self.report.copies += 1;
            }
            Command::CopyBufferToImage {
                dst,
                sub,
                at,
                src,
                size,
            } => {
                self.end_rendering();
                let region = buffer_image_region(dst, *sub, *at, *size, src);
                // SAFETY: the image is in TRANSFER_DST_OPTIMAL by the barrier before.
                unsafe {
                    d.cmd_copy_buffer_to_image(
                        cb,
                        self.env.arena.buffer,
                        dst.image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &[region],
                    )
                };
                self.report.copies += 1;
            }
            Command::CopyImageToBuffer {
                dst,
                src,
                sub,
                region: boxed,
            } => {
                self.end_rendering();
                let region = buffer_image_region(src, *sub, boxed.origin, boxed.size, dst);
                // SAFETY: the image is in TRANSFER_SRC_OPTIMAL by the barrier before.
                unsafe {
                    d.cmd_copy_image_to_buffer(
                        cb,
                        src.image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        self.env.arena.buffer,
                        &[region],
                    )
                };
                self.report.copies += 1;
            }
            Command::CopyImage(copy) => {
                let ImageCopy {
                    dst,
                    dst_sub,
                    at,
                    src,
                    src_sub,
                    region,
                } = &**copy;
                self.end_rendering();
                if src.format != dst.format && (src.is_depth() || dst.is_depth()) {
                    self.copy_depth(src, *src_sub, dst, *dst_sub, region, *at);
                    return Ok(());
                }
                let copy = vk::ImageCopy::default()
                    .src_subresource(layers_of(src, *src_sub))
                    .src_offset(offset3(region.origin))
                    .dst_subresource(layers_of(dst, *dst_sub))
                    .dst_offset(offset3(*at))
                    .extent(extent3(region.size));
                // SAFETY: layouts are TRANSFER_SRC/DST by the barriers before.
                unsafe {
                    d.cmd_copy_image(
                        cb,
                        src.image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        dst.image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &[copy],
                    )
                };
                self.report.copies += 1;
            }
            Command::ResolveImage(resolve) => {
                let ImageResolve {
                    dst,
                    dst_sub,
                    src,
                    src_sub,
                } = &**resolve;
                self.end_rendering();
                let resolve = vk::ImageResolve::default()
                    .src_subresource(layers_of(src, *src_sub))
                    .dst_subresource(layers_of(dst, *dst_sub))
                    .extent(extent3(dst.mip_extent(dst_sub.mip)));
                // SAFETY: layouts are TRANSFER_SRC/DST by the barriers before.
                unsafe {
                    d.cmd_resolve_image(
                        cb,
                        src.image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        dst.image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &[resolve],
                    )
                };
                self.report.copies += 1;
            }
            Command::Barriers(list) => {
                self.end_rendering();
                if self.barriers.conflicts(list) {
                    self.flush_barriers();
                }
                self.barriers.add(list);
                self.report.barriers += list.len() as u32;
            }
            Command::BeginQuery { pool, kind, index } => {
                self.end_rendering();
                // SAFETY: `cb` is recording and outside a rendering scope for the reset.
                unsafe {
                    d.cmd_reset_query_pool(cb, *pool, *index, 1);
                    let flags = if *kind == QueryKind::Occlusion {
                        vk::QueryControlFlags::PRECISE
                    } else {
                        vk::QueryControlFlags::empty()
                    };
                    d.cmd_begin_query(cb, *pool, *index, flags);
                }
            }
            Command::EndQuery { pool, kind, index } => {
                self.end_rendering();
                // SAFETY: `cb` is recording.
                unsafe {
                    if *kind == QueryKind::Timestamp {
                        d.cmd_reset_query_pool(cb, *pool, *index, 1);
                        d.cmd_write_timestamp2(
                            cb,
                            vk::PipelineStageFlags2::ALL_COMMANDS,
                            *pool,
                            *index,
                        );
                    } else {
                        d.cmd_end_query(cb, *pool, *index);
                    }
                }
            }
            Command::ResolveQueries {
                pool,
                first,
                count,
                dst,
            } => {
                self.end_rendering();
                // SAFETY: `cb` is recording; the destination is in the arena.
                unsafe {
                    d.cmd_copy_query_pool_results(
                        cb,
                        *pool,
                        *first,
                        *count,
                        self.env.arena.buffer,
                        *dst,
                        8,
                        vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
                    )
                };
                self.report.copies += 1;
            }
            Command::Marker(_) => {}
        }
        Ok(())
    }
}

/// Records `commands` into a one-shot command buffer, submits it and waits: for tests and tools. The device
/// layer's queue does its own submission.
pub fn run<'a>(
    ctx: &'a VkContext,
    env: ReplayEnv<'a>,
    commands: &[Command],
) -> Result<ReplayReport, ReplayError> {
    let d = &ctx.device;
    // SAFETY: every handle is created from `d` and destroyed before returning, after the fence wait.
    unsafe {
        let pool = d.create_command_pool(
            &vk::CommandPoolCreateInfo::default().queue_family_index(ctx.family),
            None,
        )?;
        let result = (|| {
            let cb = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .command_buffer_count(1),
            )?[0];
            d.begin_command_buffer(
                cb,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            let report = Replayer::new(ctx, env, cb).record(commands)?;
            d.end_command_buffer(cb)?;
            let fence = d.create_fence(&vk::FenceCreateInfo::default(), None)?;
            let buffers = [cb];
            let submit = [vk::SubmitInfo::default().command_buffers(&buffers)];
            let waited = d
                .queue_submit(ctx.queue, &submit, fence)
                .and_then(|()| d.wait_for_fences(&[fence], true, u64::MAX));
            d.destroy_fence(fence, None);
            waited?;
            Ok(report)
        })();
        d.destroy_command_pool(pool, None);
        result
    }
}

/// The DXGI format of an index buffer view as Vulkan's index type, for callers that build views.
pub fn index_type(format: u32) -> Option<vk::IndexType> {
    match dxgi_to_vk(format)? {
        vk::Format::R16_UINT => Some(vk::IndexType::UINT16),
        vk::Format::R32_UINT => Some(vk::IndexType::UINT32),
        _ => None,
    }
}
