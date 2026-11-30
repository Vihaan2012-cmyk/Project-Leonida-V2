//! Making a draw or dispatch legal: the pipeline, the push block, dynamic state and buffers, each bound only when
//! it differs from what the command buffer holds.

use ash::vk;

use super::util::{flip, rect2d};
use super::{Bound, PUSH_WORDS, Replayer};
use crate::execute::ReplayError;
use crate::execute::command::*;
use crate::pipeline::state::{RECT_LIST, default_topology, vk_topology};
use crate::pipeline::{Pipeline, PipelineKind};
use crate::root::{self, RootArguments, StageLayout};

/// Stages a pipeline has user data for: vertex, pixel, geometry or mesh, plus the compute one.
const MAX_STAGES: usize = 8;

impl Replayer<'_> {
    /// Makes a draw legal: scope open, pipeline bound, push block and dynamic state current, buffers bound.
    pub(super) fn prepare_draw(&mut self, indexed: bool) -> Result<(), ReplayError> {
        let Some(pipeline) = self.graphics.pipeline.take() else {
            return Err(ReplayError::NoPipeline("graphics"));
        };
        let result = self.draw_state(&pipeline, indexed);
        self.graphics.pipeline = Some(pipeline);
        result
    }

    pub(super) fn prepare_dispatch(&mut self) -> Result<(), ReplayError> {
        let Some(pipeline) = self.compute.pipeline.take() else {
            return Err(ReplayError::NoPipeline("compute"));
        };
        self.end_rendering();
        let result = self.bind(BindPoint::Compute, &pipeline);
        self.compute.pipeline = Some(pipeline);
        result
    }

    fn draw_state(&mut self, pipeline: &Pipeline, indexed: bool) -> Result<(), ReplayError> {
        self.begin_rendering();
        if pipeline.render_targets.len() != self.colors.len() {
            self.note("a draw with a different number of render targets than its pipeline has");
        }
        self.bind(BindPoint::Graphics, pipeline)?;
        let mesh = pipeline.kind == PipelineKind::Mesh;
        if self.dirty.any() {
            self.apply_dynamic(pipeline.depth_bounds);
        }
        if mesh {
            return Ok(());
        }
        let d = &self.ctx.device;
        let cb = self.cb;
        let topology = self
            .topology
            .and_then(vk_topology)
            .unwrap_or_else(|| default_topology(pipeline.topology, pipeline.has_geometry));
        if self.topology_applied != Some(topology) {
            // SAFETY: the pipeline declares topology dynamic.
            unsafe { d.cmd_set_primitive_topology(cb, topology) };
            self.topology_applied = Some(topology);
            self.report.stats.topology_sets += 1;
        }
        if pipeline.dynamic_polygon_mode
            && let Some(state3) = &self.ctx.dynamic_state3
        {
            let mode = if self.topology == Some(RECT_LIST) {
                vk::PolygonMode::FILL_RECTANGLE_NV
            } else {
                pipeline.polygon_mode
            };
            if self.polygon_applied != Some(mode) {
                // SAFETY: the pipeline declares the polygon mode dynamic, and the device has fill rectangles.
                unsafe { state3.cmd_set_polygon_mode(cb, mode) };
                self.polygon_applied = Some(mode);
            }
        }
        if self.vertex.any_unset() {
            let unset: Vec<u32> = self.vertex.unset().collect();
            for slot in unset {
                self.note(format!("a draw with vertex buffer slot {slot} unbound"));
            }
        }
        let mut from = 0;
        while self.vertex.any_pending()
            && let Some((first, views)) = self.vertex.next_run(from)
        {
            let count = views.len();
            let buffers = [self.env.arena.buffer; 32];
            let mut offsets = [0u64; 32];
            let mut sizes = [0u64; 32];
            let mut strides = [0u64; 32];
            for (k, view) in views.iter().enumerate() {
                let view = (*view).expect("a run holds set slots");
                offsets[k] = view.va;
                sizes[k] = u64::from(view.size).max(1);
                strides[k] = u64::from(view.stride);
            }
            // SAFETY: the stride is dynamic state of this pipeline; the ranges are in the arena.
            unsafe {
                d.cmd_bind_vertex_buffers2(
                    cb,
                    first,
                    &buffers[..count],
                    &offsets[..count],
                    Some(&sizes[..count]),
                    Some(&strides[..count]),
                )
            };
            self.vertex.applied(first, count);
            self.report.stats.vertex_binds += 1;
            from = first + count as u32;
        }
        if indexed {
            let Some(view) = self.index else {
                return Err(ReplayError::NoIndexBuffer);
            };
            let ty = if view.format == 57 {
                vk::IndexType::UINT16
            } else {
                vk::IndexType::UINT32
            };
            if self.index_applied != Some((view.va, ty)) {
                // SAFETY: the index range is in the arena.
                unsafe { d.cmd_bind_index_buffer(cb, self.env.arena.buffer, view.va, ty) };
                self.index_applied = Some((view.va, ty));
                self.report.stats.index_binds += 1;
            }
        }
        Ok(())
    }

    /// Sets the dynamic state the list changed since the last draw.
    fn apply_dynamic(&mut self, depth_bounds: bool) {
        let (d, cb) = (&self.ctx.device, self.cb);
        let area = self.render_area(self.colors.iter().copied().chain(self.depth));
        if self.dirty.viewport {
            let mut list = [vk::Viewport::default(); 16];
            let count = self.viewports.len().min(16);
            for (slot, v) in list.iter_mut().zip(&self.viewports) {
                *slot = flip(*v);
            }
            let count = if count == 0 {
                list[0] = flip(Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: area.extent.width as f32,
                    height: area.extent.height as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                });
                1
            } else {
                count
            };
            // SAFETY: `cb` is recording; the pipeline declares this state dynamic.
            unsafe { d.cmd_set_viewport_with_count(cb, &list[..count]) };
            self.report.stats.viewport_sets += 1;
        }
        if self.dirty.scissor {
            let mut list = [vk::Rect2D::default(); 16];
            let count = self.scissors.len().min(16);
            for (slot, r) in list.iter_mut().zip(&self.scissors) {
                *slot = rect2d(*r);
            }
            let count = if count == 0 {
                list[0] = area;
                1
            } else {
                count
            };
            // SAFETY: as above.
            unsafe { d.cmd_set_scissor_with_count(cb, &list[..count]) };
            self.report.stats.scissor_sets += 1;
        }
        if self.dirty.blend {
            // SAFETY: as above.
            unsafe { d.cmd_set_blend_constants(cb, &self.blend_factor) };
            self.report.stats.blend_sets += 1;
        }
        if self.dirty.stencil {
            // SAFETY: as above.
            unsafe {
                d.cmd_set_stencil_reference(
                    cb,
                    vk::StencilFaceFlags::FRONT_AND_BACK,
                    self.stencil_ref,
                )
            };
            self.report.stats.stencil_sets += 1;
        }
        if self.dirty.depth_bounds && depth_bounds {
            // SAFETY: as above; the bounds are clamped to 0..=1 when recorded.
            unsafe { d.cmd_set_depth_bounds(cb, self.depth_bounds[0], self.depth_bounds[1]) };
            self.report.stats.depth_bounds_sets += 1;
        }
        self.dirty = Default::default();
    }

    /// Binds the pipeline and the image set, and brings the push constants current with the root arguments.
    fn bind(&mut self, bind: BindPoint, pipeline: &Pipeline) -> Result<(), ReplayError> {
        let point = pipeline.bind_point();
        let (d, cb, layout) = (&self.ctx.device, self.cb, self.env.layout);
        let bound = match bind {
            BindPoint::Graphics => &mut self.graphics,
            BindPoint::Compute => &mut self.compute,
        };
        if bound.handle != pipeline.handle {
            // SAFETY: `cb` is recording and the pipeline outlives the list.
            unsafe { d.cmd_bind_pipeline(cb, point, pipeline.handle) };
            bound.handle = pipeline.handle;
            self.report.stats.pipeline_binds += 1;
            if bind == BindPoint::Graphics {
                let mut mask = 0u32;
                for slot in &pipeline.vertex_slots {
                    if slot.slot < 32 {
                        mask |= 1 << slot.slot;
                    }
                }
                self.vertex.pipeline_bound(mask);
                if pipeline.depth_bounds {
                    self.dirty.depth_bounds = true;
                }
                if pipeline.kind == PipelineKind::Mesh {
                    self.topology_applied = None;
                }
                if !pipeline.dynamic_polygon_mode {
                    self.polygon_applied = None;
                }
            }
        }
        if !bound.bindless
            && let Some(set) = self.env.bindless
        {
            // SAFETY: the set matches set 1 of the shared layout.
            unsafe { d.cmd_bind_descriptor_sets(cb, point, layout, 1, &[set], &[]) };
            bound.bindless = true;
        }
        if !bound.block_valid {
            let spill = &mut self.env.spill;
            let mut store = |bytes: &[u8]| spill.as_mut().and_then(|s| s.store(bytes));
            rebuild_block(
                bound,
                pipeline,
                self.heaps,
                self.env.arena.device_address,
                &mut store,
            )?;
        }
        if bound.block_changed || self.pushed_by != Some(bind) {
            bound.block_changed = false;
            self.pushed_by = Some(bind);
        } else {
            return Ok(());
        }
        if let Some(range) = self.pushed.update(&bound.block) {
            let words = &bound.block[range.clone()];
            // SAFETY: the layout's one range covers every stage and these words; they are plain integers read
            // as their own bytes.
            unsafe {
                let bytes =
                    std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), words.len() * 4);
                d.cmd_push_constants(
                    cb,
                    layout,
                    vk::ShaderStageFlags::ALL,
                    (range.start * 4) as u32,
                    bytes,
                )
            };
            self.report.stats.push_calls += 1;
            self.report.stats.push_words += range.len() as u32;
            self.push_trace
                .pushed(&range, shader_translate::PUSH_HEAP as usize);
        }
        Ok(())
    }

    pub(super) fn indirect(
        &mut self,
        kind: IndirectKind,
        max: u32,
        args: u64,
        stride: u32,
        count: Option<u64>,
    ) -> Result<(), ReplayError> {
        let width = match kind {
            IndirectKind::Draw => 16,
            IndirectKind::DrawIndexed => 20,
            IndirectKind::Dispatch | IndirectKind::DispatchMesh => 12,
        };
        let stride = if stride == 0 { width } else { stride };
        let mut records = (self.env.arena.buffer, args);
        let mut clamped_records = false;
        match kind {
            IndirectKind::Dispatch => self.prepare_dispatch()?,
            IndirectKind::DispatchMesh => {
                if self.ctx.mesh.is_none() {
                    self.note("DispatchMesh on a GPU without mesh shaders");
                    return Ok(());
                }
                if skip_indirect_mesh() {
                    return Ok(());
                }
                self.end_rendering();
                self.flush_barriers();
                if let Some(clamped) = crate::execute::scratch::clamp_mesh_records(
                    self.ctx,
                    self.cb,
                    self.env.arena.buffer,
                    args,
                    stride,
                    max,
                ) {
                    records = clamped;
                    clamped_records = true;
                    self.forget_applied();
                } else if max > 0 {
                    self.note(
                        "an indirect mesh dispatch whose records could not be clamped is left out",
                    );
                    return Ok(());
                }
                self.prepare_draw(false)?;
                if push_check() {
                    self.note_push_check(clamped_records);
                }
            }
            IndirectKind::Draw => self.prepare_draw(false)?,
            IndirectKind::DrawIndexed => self.prepare_draw(true)?,
        }
        let (d, cb, buffer) = (&self.ctx.device, self.cb, self.env.arena.buffer);
        let multi = self.ctx.features.multi_draw_indirect;
        // SAFETY: the pipeline, state and arena ranges are as the draw or dispatch needs.
        unsafe {
            match (kind, count) {
                (IndirectKind::Draw, Some(c)) => {
                    d.cmd_draw_indirect_count(cb, buffer, args, buffer, c, max, stride)
                }
                (IndirectKind::DrawIndexed, Some(c)) => {
                    d.cmd_draw_indexed_indirect_count(cb, buffer, args, buffer, c, max, stride)
                }
                (IndirectKind::DispatchMesh, Some(c)) => {
                    if let Some(mesh) = &self.ctx.mesh {
                        mesh.cmd_draw_mesh_tasks_indirect_count(
                            cb, records.0, records.1, buffer, c, max, stride,
                        )
                    }
                }
                (IndirectKind::DispatchMesh, None) => {
                    if let Some(mesh) = &self.ctx.mesh {
                        mesh.cmd_draw_mesh_tasks_indirect(cb, records.0, records.1, max, stride)
                    }
                }
                (IndirectKind::Draw, None) if multi || max <= 1 => {
                    d.cmd_draw_indirect(cb, buffer, args, max, stride)
                }
                (IndirectKind::DrawIndexed, None) if multi || max <= 1 => {
                    d.cmd_draw_indexed_indirect(cb, buffer, args, max, stride)
                }
                (IndirectKind::Draw, None) => {
                    for i in 0..max {
                        d.cmd_draw_indirect(cb, buffer, args + u64::from(i * stride), 1, stride)
                    }
                }
                (IndirectKind::DrawIndexed, None) => {
                    for i in 0..max {
                        d.cmd_draw_indexed_indirect(
                            cb,
                            buffer,
                            args + u64::from(i * stride),
                            1,
                            stride,
                        )
                    }
                }
                (IndirectKind::Dispatch, _) => {
                    for i in 0..max {
                        d.cmd_dispatch_indirect(cb, buffer, args + u64::from(i * stride))
                    }
                }
            }
        }
        if kind == IndirectKind::DispatchMesh
            && let Some((label, base)) = probe_mesh(&self.graphics)
            && crate::execute::gpu_timer::armed()
        {
            self.end_rendering();
            crate::execute::scratch::read_back_records(
                self.ctx,
                self.cb,
                label,
                (self.env.arena.buffer, base),
                32,
                1,
            );
        }
        if kind == IndirectKind::DispatchMesh && crate::execute::gpu_timer::armed() {
            let label = self.graphics.pipeline.as_ref().map_or_else(
                || "none".to_string(),
                |p| p.key[..4].iter().map(|x| format!("{x:02x}")).collect(),
            );
            self.end_rendering();
            crate::execute::scratch::read_back_records(
                self.ctx, self.cb, label, records, stride, max,
            );
        }
        if count.is_some() && kind == IndirectKind::Dispatch {
            self.note("an indirect dispatch with a count buffer runs every record");
        }
        match kind {
            IndirectKind::Dispatch => self.report.dispatches += max,
            _ => self.report.draws += max,
        }
        Ok(())
    }
}

impl Replayer<'_> {
    /// `LEONIDA_PUSH_CHECK=1`: what the command buffer holds in the heap words as an indirect mesh dispatch is
    /// about to run, at most 32 notes.
    fn note_push_check(&mut self, clamped: bool) {
        static NOTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if NOTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 32 {
            return;
        }
        let key = self.graphics.pipeline.as_ref().map_or_else(
            || "none".to_string(),
            |p| p.key[..4].iter().map(|x| format!("{x:02x}")).collect(),
        );
        let line = push_check_line(
            &key,
            self.env.arena.device_address,
            &self.graphics.block,
            self.pushed.words(),
            self.pushed_by,
            &self.push_trace,
            clamped,
        );
        crate::com::note(line);
    }
}

fn push_check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LEONIDA_PUSH_CHECK").is_ok_and(|v| v == "1"))
}

/// The `LEONIDA_PUSH_CHECK` note: whether words 32-33 of the block in effect (what the command buffer holds, by
/// the push shadow) and of the block about to be pushed are the current heap base, and whether a push of them was
/// recorded since the push constants were last in doubt.
fn push_check_line(
    key: &str,
    heap_base: u64,
    block: &[u32; PUSH_WORDS],
    held: Option<&[u32; PUSH_WORDS]>,
    pushed_by: Option<BindPoint>,
    trace: &crate::execute::state::PushTrace,
    clamped: bool,
) -> String {
    let heap = shader_translate::PUSH_HEAP as usize;
    let read =
        |words: &[u32; PUSH_WORDS]| u64::from(words[heap]) | u64::from(words[heap + 1]) << 32;
    let in_effect = held.map(read);
    let verdict = if in_effect == Some(heap_base) && read(block) == heap_base {
        "OK"
    } else {
        "WRONG"
    };
    format!(
        "LEONIDA_PUSH_CHECK {key}: {verdict}: heap base {heap_base:#x}; words 32-33 held by the command buffer {in_effect:#x?}, in the block {:#x};          pushed since the last layout change: heap words {} ({}); pushed for {pushed_by:?}; records clamped first: {clamped}",
        read(block),
        trace.heap_pushed(),
        trace.describe(),
    )
}

/// The first draws and dispatches whose pipeline reads a root view the list never set: its address is 0, and a
/// shader that reads through it faults.
fn note_unset_views(pipeline: &Pipeline, args: &RootArguments) {
    static NOTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    for (index, parameter) in pipeline.root.parameters.iter().enumerate() {
        let view = !matches!(
            parameter.kind,
            root::ParameterKind::Table(_) | root::ParameterKind::Constants { .. }
        );
        if view
            && args.get(index as u32) == Some(&root::RootArgument::Unset)
            && NOTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32
        {
            let key: String = pipeline.key[..4]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            crate::com::note(format!(
                "pipeline {key} runs with root view parameter {index} never set ({:?})",
                parameter.kind
            ));
        }
    }
}

/// Packs the root arguments for the pipeline's stages into the push block: the user data, the heap base and the
/// code base. A spilling signature has its array stored first.
fn rebuild_block(
    bound: &mut Bound,
    pipeline: &Pipeline,
    heaps: root::HeapBases,
    heap_base: u64,
    store: &mut dyn FnMut(&[u8]) -> Option<u64>,
) -> Result<(), ReplayError> {
    if bound.root.is_none() {
        bound.args = RootArguments::new(&pipeline.root);
    }
    let mut user = match pipeline.layouts.as_slice() {
        [] => {
            bound.plan_ok = bound.plan.build(&[]);
            root::pack(&[], &bound.args, heaps)?
        }
        [first, rest @ ..] => {
            let mut refs: [&StageLayout; MAX_STAGES] = [first; MAX_STAGES];
            let count = (1 + rest.len()).min(MAX_STAGES);
            for (slot, layout) in refs.iter_mut().zip(&pipeline.layouts) {
                *slot = layout;
            }
            bound.plan_ok = bound.plan.build(&refs[..count]);
            root::pack(&refs[..count], &bound.args, heaps)?
        }
    };
    if !user.spill.is_empty() {
        let va = store(&user.spill).ok_or(ReplayError::NoSpillSpace)?;
        user.sgprs[0] = va as u32;
        user.sgprs[1] = (va >> 32) as u32 & 0xFF;
    }
    crate::assembly::draw_trace::user_data(&pipeline.key, &user.sgprs);
    note_unset_views(pipeline, &bound.args);
    let words: [u32; PUSH_WORDS] = pipeline.push_words(&user, heap_base);
    bound.block = words;
    bound.block_valid = true;
    bound.block_changed = true;
    Ok(())
}

/// `LEONIDA_SKIP_INDIRECT_MESH=1` leaves out every indirect mesh dispatch: for finding whether the device losses
/// in them are all that stops the world drawing.
/// `LEONIDA_PROBE_MESH=<key prefix>`: for the first draws with that mesh pipeline, notes its user SGPRs s16-s24 and,
/// reading game memory on the CPU, the first words of the buffer the V# 96 bytes into the table s17 points at
/// (where the world's light-list mesh shaders read a loop count).
fn probe_mesh(bound: &super::Bound) -> Option<(String, u64)> {
    static PREFIX: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    static NOTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let prefix = PREFIX
        .get_or_init(|| std::env::var("LEONIDA_PROBE_MESH").ok())
        .as_deref()?;
    let pipeline = bound.pipeline.as_ref()?;
    let key: String = pipeline.key[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if !key.starts_with(prefix) {
        return None;
    }
    let user = &bound.block[16..25];
    let read = |address: u64, words: usize| -> Option<Vec<u32>> {
        crate::resource::host::backed(address, words as u64 * 4, false).then(|| {
            // SAFETY: checked to be committed, readable host memory of that length.
            unsafe { std::slice::from_raw_parts(address as usize as *const u32, words) }.to_vec()
        })
    };
    let table = u64::from(user[1]);
    let sharp = read(table + 96, 4);
    let base = sharp
        .as_ref()
        .map(|v| u64::from(v[0]) | (u64::from(v[1] & 0xffff) << 32));
    if NOTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 12 {
        let words = base.and_then(|b| read(b, 8));
        crate::com::note(format!(
            "LEONIDA_PROBE_MESH {key}: s16-s24 {user:08x?}; V# at {:#x}: {sharp:08x?}; its buffer at {base:#x?}: {words:08x?}",
            table + 96
        ));
    }
    Some((format!("probe {key}"), base?))
}

fn skip_indirect_mesh() -> bool {
    static SKIP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SKIP.get_or_init(|| std::env::var("LEONIDA_SKIP_INDIRECT_MESH").is_ok_and(|v| v == "1"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execute::state::PushTrace;

    const HEAP: u64 = 0x16_7ff1_0000;

    fn block(heap: u64) -> [u32; PUSH_WORDS] {
        let mut words = [0; PUSH_WORDS];
        words[32] = heap as u32;
        words[33] = (heap >> 32) as u32;
        words
    }

    #[test]
    fn a_held_block_with_the_heap_base_is_ok() {
        let mut trace = PushTrace::default();
        trace.pushed(&(0..PUSH_WORDS), 32);
        let words = block(HEAP);
        let line = push_check_line(
            "e2883470",
            HEAP,
            &words,
            Some(&words),
            Some(BindPoint::Graphics),
            &trace,
            true,
        );
        assert!(line.contains("e2883470: OK"), "{line}");
        assert!(line.contains("heap words true"), "{line}");
    }

    #[test]
    fn zero_heap_words_in_the_command_buffer_or_nothing_pushed_is_wrong() {
        let trace = PushTrace::default();
        let words = block(HEAP);
        let zero = block(0);
        let line = push_check_line("k", HEAP, &words, Some(&zero), None, &trace, false);
        assert!(line.contains("k: WRONG"), "{line}");
        assert!(line.contains("heap words false"), "{line}");
        let line = push_check_line("k", HEAP, &words, None, None, &trace, false);
        assert!(line.contains("k: WRONG"), "{line}");
        let line = push_check_line("k", HEAP, &zero, Some(&words), None, &trace, false);
        assert!(line.contains("k: WRONG"), "{line}");
    }
}
