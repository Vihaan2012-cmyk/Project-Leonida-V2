//! `Executor`: closed command lists replayed on the Vulkan queue.
//!
//! One `ExecuteCommandLists` call is one submission: every list is converted to replay commands (`bridge`), the
//! descriptors they can reach are registered and the bindless set brought up to date, the lists are recorded (host
//! memory copied into a mirrored window first, what the GPU wrote copied back after) and the call returns when the
//! GPU has finished. A long list goes into several command buffers, each submitted as it is finished so the GPU
//! works while the rest is recorded. Submissions run one at a time.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use ash::vk;
use content_filter::{DrawDecision, ResourceId as FilterId, Verdict};

use super::bridge::{self, BufferRef, Converted, Objects, Resolver};
use super::hooks;
use super::indirect::IndirectLayout;
use super::objects::{pipeline_of, resource_of, root_of, signature_of};
use super::pipelines::PendingPipeline;
use super::resapi::image_ref;
use super::state::Assembly;
use super::sweep::SweepQueue;
use super::views::identity;
use crate::com::{self, ComPtr, Kind};
use crate::compile_queue::DrawPolicy;
use crate::descriptor::fasthash::FastSet;
use crate::descriptor::vulkan::ViewInfo;
use crate::descriptor::{self, gfx10};
use crate::execute::{
    Arena, ImageRef, ReplayEnv, Replayer, SpillAllocator, TargetView,
    barrier::{COPY_DEST, NON_PIXEL_SHADER_RESOURCE, PIXEL_SHADER_RESOURCE},
};
use crate::heap;
use crate::list;
use crate::memory::Backing;
use crate::queue::{Executor, QueueInfo, TileCall};
use crate::resource::{Origin, Resource, ResourceId, Resources};
use crate::root::{HeapBases, ParameterKind, RangeType, RootSignature};
use crate::stream::{self, CommandStream};

pub struct AssemblyExecutor {
    asm: Arc<Assembly>,
}

impl AssemblyExecutor {
    pub fn new(asm: Arc<Assembly>) -> AssemblyExecutor {
        AssemblyExecutor { asm }
    }
}

/// Where the process's commit goes: Leonida's heap, the layer's Vulkan memory in system RAM by class, and the
/// rest (the game's own memory, the driver's and the compiler's), with what the system has left.
fn commit_line(counters: &crate::memory::Counters) -> String {
    const MIB: u64 = 1 << 20;
    let private = crate::compile_queue::private_bytes();
    let heap = crate::memory::OWN_HEAP_BYTES.load(std::sync::atomic::Ordering::Relaxed);
    let [targets, game, textures] = counters.spilled;
    format!(
        "commit: {} MiB private, of it {} MiB Leonida's heap; in system RAM by Vulkan: {} MiB textures, {} MiB          targets, {} MiB of the game's own memory mapped for the GPU; {} MiB the game's, the driver's and the rest;          the system has {} MiB left",
        private / MIB,
        heap / MIB,
        textures / MIB,
        targets / MIB,
        game / MIB,
        private.saturating_sub(heap) / MIB,
        crate::compile_queue::commit_left() / MIB
    )
}

fn report_sweep(queue: &SweepQueue, idle: u64, cut_short: bool) {
    if !queue.handles.is_empty() {
        let handles: Vec<String> = queue.handles.iter().map(|h| format!("{h:#x}")).collect();
        com::note(format!("textures let go: {}", handles.join(" ")));
    }
    com::note(format!(
        "textures: {} images no program used for {idle} submissions were let go ({} slots, {} of {} found{}); sweep took {:.1} ms in {} steps: {}",
        queue.freed,
        queue.slots,
        queue.found - queue.len(),
        queue.found,
        if cut_short {
            ", cut short by the next sweep"
        } else {
            ""
        },
        queue.spent.total().as_secs_f64() * 1000.0,
        queue.steps,
        queue.spent.describe()
    ));
}

/// Which idle textures' images are let go (`LEONIDA_TEXTURE_EVICT`). Letting go of textures a bindless slot holds
/// lost the device in the world's indirect mesh dispatches within minutes in every boot (45-56), even with the views
/// and images let go kept alive; a boot without it ran on past them, but its textures grew by 9 GB in nine minutes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Eviction {
    /// `0`: none.
    Off,
    /// The default: only textures no bindless slot holds, so no descriptor is written.
    Unslotted,
    /// `1`: every idle texture, its slots given fallbacks.
    All,
}

fn texture_eviction() -> Eviction {
    static MODE: std::sync::OnceLock<Eviction> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("LEONIDA_TEXTURE_EVICT").as_deref() {
        Ok("0") => Eviction::Off,
        Ok("1") => Eviction::All,
        _ => Eviction::Unslotted,
    })
}

impl Executor for AssemblyExecutor {
    fn execute(&self, _queue: &QueueInfo, lists: &[Arc<CommandStream>]) {
        if let Err(e) = self.asm.execute(lists) {
            com::note_once(format!("a submission failed: {e}"));
            if e == vk::Result::ERROR_DEVICE_LOST {
                let queue = *self
                    .asm
                    .gpu
                    .vulkan
                    .queue
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(last) = crate::execute::checkpoints::report(queue) {
                    com::note_once(format!("LEONIDA_CHECKPOINTS: the GPU last reached {last}"));
                }
                if let Some(markers) = crate::execute::checkpoints::report_markers() {
                    com::note_once(format!("LEONIDA_CHECKPOINTS: markers: {markers}"));
                }
                if let Some(fault) = crate::execute::checkpoints::fault() {
                    let heap = self.asm.resources().space().heap_base();
                    com::note_once(format!(
                        "LEONIDA_CHECKPOINTS: the device fault: {fault} (game address = fault address - {heap:#x})"
                    ));
                }
            }
        }
    }

    fn tile_mappings(&self, _queue: &QueueInfo, call: TileCall) {
        let what = match call {
            TileCall::MapX(map) => {
                let problems = {
                    let resources = self.asm.resources();
                    let mut space = resources.space();
                    crate::tilex::apply_to_space(&map, &mut space)
                };
                for problem in problems.iter().take(4) {
                    com::note_once(problem.clone());
                }
                return;
            }
            TileCall::Update { .. } => "UpdateTileMappings",
            TileCall::Copy { .. } => "CopyTileMappings",
        };
        com::note_once(format!(
            "{what} was called; tiles are heap memory this layer has no heaps for, so the mapping is not applied"
        ));
    }
}

/// How often a large descriptor heap is looked through again for descriptors the title wrote itself.
const HEAP_SCAN_INTERVAL: Duration = Duration::from_millis(100);
/// How often the submissions' timings are noted.
const TIMINGS_EVERY: Duration = Duration::from_secs(30);
const SMALL_HEAP: u32 = 4096;
const UNBOUNDED_TABLE: u64 = 1 << 16;

/// What the conversion needs of the assembly, over the resource store locked for the submission.
struct Context<'a> {
    asm: &'a Assembly,
    resources: &'a Resources,
    filter: Option<hooks::FilterHandle>,
    /// The tables (root signature, parameter, handle) whose descriptors were registered in this submission: the
    /// heap does not change while its lists are converted, so a table bound again registers nothing new.
    tables: RefCell<FastSet<(usize, u32, u64)>>,
}

/// A heap's type and GPU start, through its own vtable: the heap object is the heap step's.
fn heap_words(ptr: *mut c_void) -> Option<([u32; 4], u64)> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` is a COM object of this layer; slots 8 and 10 of a descriptor heap are `GetDesc` (buffer
    // first) and `GetGPUDescriptorHandleForHeapStart`.
    unsafe {
        if com::kind_of(ptr)? != Kind::DescriptorHeap {
            return None;
        }
        let vtable = *(ptr as *const *const usize);
        let get_desc: unsafe extern "win64" fn(*mut u32, *mut c_void) -> *mut u32 =
            std::mem::transmute(*vtable.add(8));
        let get_gpu: unsafe extern "win64" fn(*mut c_void) -> u64 =
            std::mem::transmute(*vtable.add(10));
        let mut desc = [0u32; 4];
        get_desc(desc.as_mut_ptr(), ptr);
        Some((desc, get_gpu(ptr)))
    }
}

impl Context<'_> {
    fn target(&self, handle: u64, depth: bool) -> Option<TargetView> {
        // SAFETY: a CPU descriptor handle of a heap this layer made is 32 readable bytes.
        let words = unsafe { descriptor::read_slot(handle) };
        let image = gfx10::decode_image(&words)?;
        let found = self.resources.target_for(&image, depth);
        if super::draw_trace::enabled() {
            super::draw_trace::target(&image, found.as_ref().map(|(r, _)| *r));
        }
        let Some((resource, info)) = found else {
            if self.resources.view_for(&image).is_some() {
                com::note_once(format!(
                    "a {} view at {:#x} ({}x{}) names memory where no {} of that size is placed: not bound",
                    if depth { "depth" } else { "render target" },
                    image.address,
                    image.width,
                    image.height,
                    if depth {
                        "depth buffer"
                    } else {
                        "colour target"
                    }
                ));
            }
            return None;
        };
        let gpu = resource.image.as_ref()?;
        let info = ViewInfo { mips: 1, ..info };
        let aspect = if depth {
            gpu.aspect
        } else {
            vk::ImageAspectFlags::COLOR
        };
        let attachment = if depth {
            vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT
        } else {
            vk::ImageUsageFlags::COLOR_ATTACHMENT
        };
        let view = self
            .asm
            .views
            .get(gpu.image, &info, aspect, identity(), gpu.usage & attachment)
            .ok()?;
        crate::execute::checkpoints::describe_view(view, || {
            format!(
                "resource {} {:?} {}x{}x{} at {:#x}, image {:#x}, {} MiB",
                resource.id,
                resource.origin,
                resource.desc.width,
                resource.desc.height,
                resource.desc.depth_or_array_size,
                resource.address,
                ash::vk::Handle::as_raw(gpu.image),
                resource.size >> 20
            )
        });
        Some(TargetView {
            view,
            format: info.format,
            extent: [
                (gpu.extent[0] >> info.base_mip).max(1),
                (gpu.extent[1] >> info.base_mip).max(1),
            ],
            samples: vk::SampleCountFlags::from_raw(gpu.samples),
        })
    }

    /// Registers the descriptors in `count` slots at `start`, which lie in a heap of this device.
    fn scan(&self, start: u64, count: u64, samplers: bool) {
        if count == 0 {
            return;
        }
        // SAFETY: the slots lie inside a descriptor heap whose bytes are committed host memory (checked by the
        // caller against the heap's extent).
        let words =
            unsafe { std::slice::from_raw_parts(start as usize as *const u32, count as usize * 8) };
        let mut descriptors = self.asm.descriptors();
        if samplers {
            descriptors.scan_samplers_with(words, 8, |_, registration| {
                if registration.new {
                    self.asm.bindless.note_sampler(registration.index);
                }
            });
        } else {
            let mut released = Vec::new();
            descriptors.track_textures_with(
                start,
                words,
                8,
                |registration| {
                    if registration.new {
                        self.asm.bindless.note_texture(registration.index);
                    }
                },
                |index| released.push(index),
            );
            if !released.is_empty() {
                self.asm.bindless.forget_textures(&released);
            }
        }
    }
}

/// The objects of a device, which need nothing locked.
struct Live;

impl Objects for Live {
    fn pipeline(&self, object: &ComPtr) -> Option<Arc<dyn PendingPipeline>> {
        // SAFETY: a COM object the title named in a list.
        unsafe { pipeline_of(object.as_ptr()) }
    }

    fn command_signature(&self, object: &ComPtr) -> Option<IndirectLayout> {
        // SAFETY: as `pipeline`.
        unsafe { signature_of(object.as_ptr()) }
    }

    fn bundle(&self, object: &ComPtr) -> Option<Arc<CommandStream>> {
        // SAFETY: as `pipeline`.
        unsafe { list::closed_stream(object.as_ptr()) }
    }
}

impl Objects for Context<'_> {
    fn pipeline(&self, object: &ComPtr) -> Option<Arc<dyn PendingPipeline>> {
        Live.pipeline(object)
    }

    fn command_signature(&self, object: &ComPtr) -> Option<IndirectLayout> {
        Live.command_signature(object)
    }

    fn bundle(&self, object: &ComPtr) -> Option<Arc<CommandStream>> {
        Live.bundle(object)
    }
}

impl Resolver for Context<'_> {
    fn buffer(&self, resource: &ComPtr) -> Option<BufferRef> {
        // SAFETY: a COM object the title named in a list.
        let id = unsafe { resource_of(resource.as_ptr()) }?.id;
        let r = self.resources.get(id)?;
        r.desc.is_buffer().then_some(BufferRef {
            address: r.address,
            size: r.desc.width,
        })
    }

    fn image(&self, resource: &ComPtr) -> Option<ImageRef> {
        // SAFETY: as `buffer`.
        let id = unsafe { resource_of(resource.as_ptr()) }?.id;
        image_ref(self.resources.get(id)?)
    }

    fn buffer_containing(&self, address: u64) -> Option<BufferRef> {
        let (id, _) = self.resources.find(address)?;
        let r = self.resources.get(id)?;
        r.desc.is_buffer().then_some(BufferRef {
            address: r.address,
            size: r.desc.width,
        })
    }

    fn root_signature(&self, object: &ComPtr) -> Option<Arc<RootSignature>> {
        // SAFETY: as `buffer`.
        unsafe { root_of(object.as_ptr()) }
    }

    fn heap_bases(&self, heaps: &[ComPtr]) -> HeapBases {
        let mut bases = HeapBases::default();
        for heap in heaps {
            let Some((desc, gpu)) = heap_words(heap.as_ptr()) else {
                continue;
            };
            match desc[0] {
                heap::TYPE_CBV_SRV_UAV => bases.resource = gpu as u32,
                heap::TYPE_SAMPLER => bases.sampler = gpu as u32,
                _ => continue,
            }
            if desc[2] & heap::FLAG_SHADER_VISIBLE != 0 && gpu != 0 {
                self.scan_heap(desc[0] == heap::TYPE_SAMPLER, gpu, desc[1]);
            }
        }
        bases
    }

    fn color_target(&self, handle: u64) -> Option<TargetView> {
        self.target(handle, false)
    }

    fn depth_target(&self, handle: u64) -> Option<TargetView> {
        self.target(handle, true)
    }

    fn table_bound(&self, root: &RootSignature, param: u32, handle: u64) {
        let key = (std::ptr::from_ref(root) as usize, param, handle);
        if !self.tables.borrow_mut().insert(key) {
            return;
        }
        let Some(core) = self.asm.core.get() else {
            return;
        };
        let Some(ParameterKind::Table(ranges)) =
            root.parameters.get(param as usize).map(|p| &p.kind)
        else {
            return;
        };
        let Some(info) = core.heaps.find(handle) else {
            return;
        };
        let end = info.gpu_start + info.bytes();
        let step = u64::from(info.increment);
        let mut next = handle;
        for range in ranges {
            let start = if range.offset == 0xFFFF_FFFF {
                next
            } else {
                handle + u64::from(range.offset) * step
            };
            let room = end.saturating_sub(start) / step;
            let count = if range.count == u32::MAX {
                room.min(UNBOUNDED_TABLE)
            } else {
                u64::from(range.count).min(room)
            };
            next = start + count * step;
            match range.kind {
                RangeType::Srv | RangeType::Uav => self.scan(start, count, false),
                RangeType::Sampler => self.scan(start, count, true),
                RangeType::Cbv => {}
            }
        }
    }

    fn filters_draws(&self) -> bool {
        self.filter.is_some()
    }

    fn skip_draw(&self, buffers: &[u64]) -> bool {
        let Some(filter) = self.filter.as_ref() else {
            return false;
        };
        for &address in buffers {
            if let Some((id, _)) = self.resources.find(address)
                && let Some(resource) = self.resources.get(id)
            {
                filter.on_first_use(FilterId(u64::from(id)), || resource.placed_bytes());
            }
        }
        filter.on_draw(buffers) == DrawDecision::Skip
    }
}

impl Context<'_> {
    /// Looks through a whole shader-visible heap for descriptors the title wrote itself, for root signatures that
    /// index the heap directly. A large heap is only looked through again after `HEAP_SCAN_INTERVAL`.
    fn scan_heap(&self, samplers: bool, gpu: u64, count: u32) {
        let now = Instant::now();
        {
            let mut scans = self
                .asm
                .scans
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(last) = scans.get(&gpu)
                && count > SMALL_HEAP
                && now.duration_since(*last) < HEAP_SCAN_INTERVAL
            {
                return;
            }
            scans.insert(gpu, now);
        }
        self.scan(gpu, u64::from(count), samplers);
    }
}

/// How many emptied replay command vectors are kept for the next submission.
const MAX_SPARE: usize = 8;
/// Vectors that grew past this many commands are freed instead of kept.
const MAX_SPARE_COMMANDS: usize = 1 << 19;

/// Commands in the first command buffer of a long list; each one after it takes twice as many.
pub(super) const FIRST_CHUNK: usize = 1024;

/// The command buffers one `execute` records, submitted as they are finished so the GPU starts on a long list
/// while the rest of it is still being recorded. Dropping it waits for the queue if it submitted work that was
/// not waited for, then frees the buffers.
struct Submission<'a> {
    asm: &'a Assembly,
    pool: vk::CommandPool,
    buffers: Vec<vk::CommandBuffer>,
    submitted: bool,
    waited: bool,
    /// A Vulkan call failed while cutting a buffer: nothing more is recorded.
    broken: Option<vk::Result>,
    end: Duration,
    submit: Duration,
}

impl<'a> Submission<'a> {
    fn new(asm: &'a Assembly, pool: vk::CommandPool) -> Submission<'a> {
        Submission {
            asm,
            pool,
            buffers: Vec::new(),
            submitted: false,
            waited: false,
            broken: None,
            end: Duration::ZERO,
            submit: Duration::ZERO,
        }
    }

    /// A new command buffer, recording.
    fn begin(&mut self) -> Result<vk::CommandBuffer, vk::Result> {
        let d = &self.asm.gpu.ctx.device;
        // SAFETY: the buffer comes from a pool of this device; it is freed after the queue is done with it.
        unsafe {
            let cb = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.pool)
                    .command_buffer_count(1),
            )?[0];
            self.buffers.push(cb);
            d.begin_command_buffer(
                cb,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            Ok(cb)
        }
    }

    fn send(&mut self, cb: vk::CommandBuffer, fence: vk::Fence) -> Result<(), vk::Result> {
        let d = &self.asm.gpu.ctx.device;
        let mut mark = Instant::now();
        // SAFETY: `cb` is recording and has no open rendering scope.
        unsafe { d.end_command_buffer(cb)? };
        self.end += lap(&mut mark);
        let buffers = [cb];
        let submit = [vk::SubmitInfo::default().command_buffers(&buffers)];
        let queue = self
            .asm
            .gpu
            .vulkan
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // SAFETY: the buffer is ended and used by this submission only.
        unsafe { d.queue_submit(*queue, &submit, fence)? };
        self.submit += lap(&mut mark);
        self.submitted = true;
        Ok(())
    }

    /// Ends and submits `cb`, which the replay leaves outside a rendering scope, and starts the next one.
    fn cut(&mut self, cb: vk::CommandBuffer) -> Result<vk::CommandBuffer, vk::Result> {
        if let Some(e) = self.broken {
            return Err(e);
        }
        self.send(cb, vk::Fence::null())
            .and_then(|()| self.begin())
            .inspect_err(|e| self.broken = Some(*e))
    }

    /// Ends and submits the last buffer, with the fence.
    fn finish(&mut self, cb: vk::CommandBuffer, fence: vk::Fence) -> Result<(), vk::Result> {
        self.send(cb, fence)
    }

    fn wait(&mut self, fence: vk::Fence) -> Result<(), vk::Result> {
        let d = &self.asm.gpu.ctx.device;
        // SAFETY: the fence was submitted with the last buffer.
        unsafe {
            d.wait_for_fences(&[fence], true, u64::MAX)?;
            d.reset_fences(&[fence])?;
        }
        self.waited = true;
        Ok(())
    }
}

impl Drop for Submission<'_> {
    fn drop(&mut self) {
        let d = &self.asm.gpu.ctx.device;
        // SAFETY: after the wait nothing uses the buffers; without one, the queue is drained first.
        unsafe {
            if self.submitted && !self.waited {
                let queue = self
                    .asm
                    .gpu
                    .vulkan
                    .queue
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let _ = d.queue_wait_idle(*queue);
            }
            if !self.buffers.is_empty() {
                d.free_command_buffers(self.pool, &self.buffers);
            }
        }
    }
}

/// The time since `*mark`, which moves to now.
fn lap(mark: &mut Instant) -> Duration {
    let now = Instant::now();
    let spent = now.duration_since(*mark);
    *mark = now;
    spent
}

/// Longest a root view is taken to be, as the command does not say: a constant buffer's most.
const ROOT_VIEW_BYTES: u64 = 64 * 1024;

/// The `(va, len)` ranges the lists read as buffers: vertex and index buffers, root views, indirect arguments and
/// counts, and the constant buffers views were made over since the last submission (`hot`).
fn buffer_reads(converted: &[Converted], hot: &[(u64, u64)]) -> Vec<(u64, u64)> {
    use crate::execute::Command;
    let mut reads: Vec<(u64, u64)> = hot.to_vec();
    for list in converted {
        for command in &list.commands {
            match command {
                Command::SetVertexBuffers { views, .. } => {
                    reads.extend(views.iter().map(|v| (v.va, u64::from(v.size))))
                }
                Command::SetIndexBuffer(Some(view)) => reads.push((view.va, u64::from(view.size))),
                Command::SetRootView { va, .. } => reads.push((*va, ROOT_VIEW_BYTES)),
                Command::ExecuteIndirect {
                    max_count,
                    args,
                    stride,
                    count,
                    ..
                } => {
                    reads.push((*args, u64::from(*max_count) * u64::from(*stride)));
                    if let Some(count) = count {
                        reads.push((*count, 4));
                    }
                }
                _ => {}
            }
        }
    }
    merge_ranges(reads)
}

/// Merges address ranges that touch or overlap.
fn merge_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.retain(|r| r.1 > 0);
    ranges.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (start, len) in ranges {
        match out.last_mut() {
            Some(last) if start <= last.0 + last.1 => last.1 = last.1.max(start + len - last.0),
            _ => out.push((start, len)),
        }
    }
    out
}

impl Assembly {
    /// Texels the title wrote into placed texture memory reach the image before the GPU reads it: at each
    /// transition out of a copy destination or an undefined state.
    /// Makes the deferred images of the textures this submission uses: those its copies and barriers name and
    /// those registered for shaders since the last submission.
    /// After a submission: the textures its programs used (`Bindless::take_feedback`) are marked with this
    /// submission, evicted slots among them made again, and (unless `LEONIDA_TEXTURE_EVICT=0`) the images of placed
    /// textures no program used for `IDLE` submissions are let go: game memory keeps their texels, as it is the only
    /// copy on the console, and a use makes them again. Every `SWEEP` submissions finds those textures; a few go
    /// after each submission, within a time budget (`sweep::BUDGET`). Returns the time the sweep took.
    fn track_texture_use(&self, resources: &mut Resources) -> Duration {
        const SWEEP: u64 = 120;
        const IDLE: u64 = 600;
        static TICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        static QUEUE: std::sync::Mutex<SweepQueue> = std::sync::Mutex::new(SweepQueue::new());
        let tick = TICK.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        resources.set_tick(tick);
        let used = self.bindless.take_feedback();
        for id in self.bindless.owners_of(&used) {
            resources.mark_used(id, tick);
        }
        self.bindless.revive(&used);
        let mode = texture_eviction();
        if tick <= IDLE || mode == Eviction::Off {
            return Duration::ZERO;
        }
        let started = Instant::now();
        let mut queue = QUEUE.lock().unwrap_or_else(PoisonError::into_inner);
        if tick.is_multiple_of(SWEEP) {
            if !queue.is_empty() {
                report_sweep(&queue, IDLE, true);
            }
            let scanning = Instant::now();
            let mut idle = resources.idle_textures(tick - IDLE);
            if mode == Eviction::Unslotted {
                idle.retain(|id| self.bindless.slots_of(&std::collections::HashSet::from([*id])).is_empty());
            }
            queue.refill(idle, tick - IDLE, scanning.elapsed());
        }
        while !queue.is_empty() {
            let step = queue.next_step(|id, before| {
                resources.is_idle_texture(id, before)
                    && (mode != Eviction::Unslotted
                        || self
                            .bindless
                            .slots_of(&std::collections::HashSet::from([id]))
                            .is_empty())
            });
            if !step.is_empty() {
                let step: std::collections::HashSet<ResourceId> = step.into_iter().collect();
                self.let_go(resources, &step, &mut queue);
            }
            if !queue.may_continue(started) {
                break;
            }
        }
        if queue.is_empty() && queue.found > 0 {
            report_sweep(&queue, IDLE, false);
            queue.found = 0;
        }
        started.elapsed()
    }

    /// The fallbacks go into the slots that hold `step`'s images, then the images are let go.
    fn let_go(
        &self,
        resources: &mut Resources,
        step: &std::collections::HashSet<ResourceId>,
        queue: &mut SweepQueue,
    ) {
        let mut mark = Instant::now();
        let mut lap = || {
            let spent = mark.elapsed();
            mark = Instant::now();
            spent
        };
        let slots = self.bindless.slots_of(step);
        queue.spent.slots += lap();
        self.bindless.evict_slots(&slots);
        queue.spent.write += lap();
        queue.slots += slots.len();
        queue.steps += 1;
        let log = crate::execute::checkpoints::enabled();
        for &id in step {
            let evicted = resources.evict(id);
            queue.spent.evict += lap();
            if let Some(image) = evicted {
                self.bindless.audit_destroyed(image, "evicted");
                self.views.forget(image);
                queue.spent.forget += lap();
                queue.freed += 1;
                if log {
                    use ash::vk::Handle;
                    queue.handles.push(image.as_raw());
                }
            }
        }
    }

    fn materialize_used(&self, resources: &mut Resources, lists: &[Arc<CommandStream>]) {
        let mut wanted: Vec<ResourceId> = self
            .bindless
            .pending_addresses(&self.descriptors())
            .into_iter()
            .filter_map(|address| resources.deferred_at(address))
            .collect();
        let mut named = |object: &ComPtr| {
            // SAFETY: a COM object the title named in a list.
            if let Some(found) = unsafe { resource_of(object.as_ptr()) }
                && resources.get(found.id).is_some_and(|r| r.deferred)
            {
                wanted.push(found.id);
            }
        };
        let mut written = Vec::new();
        for list in lists {
            for command in &list.commands {
                let dst = match command {
                    stream::Command::CopyTextureRegion(copy) => match &copy.dst {
                        stream::CopyLocation::Subresource { resource, .. }
                        | stream::CopyLocation::Placed { resource, .. } => Some(resource),
                    },
                    stream::Command::CopyResource { dst, .. }
                    | stream::Command::ResolveSubresource { dst, .. } => Some(dst),
                    _ => None,
                };
                // SAFETY: a COM object the title named in a list.
                if let Some(found) = dst.and_then(|d| unsafe { resource_of(d.as_ptr()) }) {
                    written.push(found.id);
                }
                match command {
                    stream::Command::CopyTextureRegion(copy) => {
                        for location in [&copy.dst, &copy.src] {
                            match location {
                                stream::CopyLocation::Subresource { resource, .. }
                                | stream::CopyLocation::Placed { resource, .. } => named(resource),
                            }
                        }
                    }
                    stream::Command::CopyResource { dst, src } => {
                        named(dst);
                        named(src);
                    }
                    stream::Command::ResourceBarrier(barriers) => {
                        for barrier in barriers {
                            if let stream::Barrier::Transition { resource, .. } = barrier {
                                named(resource);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        for id in written {
            resources.mark_gpu_written(id);
        }
        wanted.sort_unstable();
        wanted.dedup();
        for id in wanted {
            if let Err(e) = resources.materialize(id) {
                com::note_once(format!("a deferred texture's image could not be made: {e}"));
            }
        }
    }

    fn refresh_placed_textures(&self, resources: &Resources, lists: &[Arc<CommandStream>]) {
        for list in lists {
            for command in &list.commands {
                let stream::Command::ResourceBarrier(barriers) = command else {
                    continue;
                };
                for barrier in barriers {
                    let stream::Barrier::Transition {
                        resource,
                        before,
                        after,
                        ..
                    } = barrier
                    else {
                        continue;
                    };
                    let reads = after & (PIXEL_SHADER_RESOURCE | NON_PIXEL_SHADER_RESOURCE) != 0;
                    let written = before & COPY_DEST != 0 || *before == 0xFFFF_FFFF;
                    if !(reads && written) {
                        continue;
                    }
                    // SAFETY: a COM object the title named.
                    let Some(object) = (unsafe { resource_of(resource.as_ptr()) }) else {
                        continue;
                    };
                    if resources
                        .get(object.id)
                        .is_some_and(|r| r.origin == Origin::Placed && r.image.is_some())
                        && let Err(e) = resources.upload_texture(object.id)
                        && !matches!(e, crate::resource::ResourceError::Unmapped(_))
                    {
                        com::note_once(format!("placed texture texels were not read: {e}"));
                    }
                }
            }
        }
    }

    /// Tells the content filter of the bytes copied into resources.
    fn filter_uploads(
        &self,
        filter: &hooks::FilterHandle,
        resources: &Resources,
        lists: &[Arc<CommandStream>],
    ) {
        const LIMIT: u64 = 256 << 20;
        for list in lists {
            for command in &list.commands {
                match command {
                    stream::Command::CopyBufferRegion {
                        dst,
                        dst_offset,
                        src,
                        src_offset,
                        bytes,
                    } => {
                        // SAFETY: COM objects the title named.
                        let (d, s) =
                            unsafe { (resource_of(dst.as_ptr()), resource_of(src.as_ptr())) };
                        let (Some(d), Some(s)) = (d, s) else { continue };
                        let Some(from) = resources.get(s.id).and_then(|r| r.cpu_address()) else {
                            continue;
                        };
                        if *bytes > LIMIT {
                            continue;
                        }
                        // SAFETY: the source is host memory at its address, `bytes` long inside the resource.
                        let data = unsafe {
                            std::slice::from_raw_parts(
                                (from + src_offset) as usize as *const u8,
                                *bytes as usize,
                            )
                        };
                        filter.on_upload(FilterId(u64::from(d.id)), *dst_offset, data);
                    }
                    stream::Command::CopyTextureRegion(copy) => {
                        let (
                            stream::CopyLocation::Subresource { resource: dst, .. },
                            stream::CopyLocation::Placed {
                                resource: src,
                                footprint,
                            },
                        ) = (&copy.dst, &copy.src)
                        else {
                            continue;
                        };
                        // SAFETY: COM objects the title named.
                        let (d, s) =
                            unsafe { (resource_of(dst.as_ptr()), resource_of(src.as_ptr())) };
                        let (Some(d), Some(s)) = (d, s) else { continue };
                        let Some(from) = resources.get(s.id).and_then(|r| r.cpu_address()) else {
                            continue;
                        };
                        let len = u64::from(footprint.row_pitch)
                            * u64::from(footprint.height)
                            * u64::from(footprint.depth.max(1));
                        if len > LIMIT || len == 0 {
                            continue;
                        }
                        // SAFETY: the footprint lies inside the upload buffer's host memory.
                        let data = unsafe {
                            std::slice::from_raw_parts(
                                (from + footprint.offset) as usize as *const u8,
                                len as usize,
                            )
                        };
                        filter.on_upload(FilterId(u64::from(d.id)), 0, data);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Under the wait policy, waits for the build of every pipeline the lists draw or dispatch with. It runs before
    /// anything is locked: the builds put shader code in memory the resource store hands out.
    /// Asks for every pipeline the lists use before waiting for any, so they build side by side: waiting for each
    /// as it was found built a world's first frames one pipeline at a time. Graphics pipelines are waited for only
    /// for `graphics_wait` and compute ones for `compute_wait`, after which their draws and dispatches are left out
    /// of this submission (they come back once built): a loading screen's fade stalled for seconds on pipelines of
    /// the world drawn behind it, and the world's first frames for a minute on each of a few compute programs of
    /// tens of megabytes of SPIR-V.
    fn wait_for_pipelines(&self, lists: &[Arc<CommandStream>]) {
        if self.pipeline_service.draw_policy() != DrawPolicy::Wait {
            return;
        }
        let mut seen: Vec<Arc<dyn PendingPipeline>> = Vec::new();
        for list in lists {
            for pipeline in bridge::used_pipelines(list, &Live) {
                if !seen
                    .iter()
                    .any(|s| std::ptr::addr_eq(Arc::as_ptr(s), Arc::as_ptr(&pipeline)))
                {
                    pipeline.request();
                    seen.push(pipeline);
                }
            }
        }
        let now = Instant::now();
        let graphics = graphics_wait().map(|budget| now + budget);
        let compute = compute_wait().map(|budget| now + budget);
        for pipeline in &seen {
            match if pipeline.compute() {
                compute
            } else {
                graphics
            } {
                Some(deadline) => pipeline.wait_until(deadline),
                None => {
                    let _ = pipeline.resolve();
                }
            }
        }
    }

    pub fn execute(&self, lists: &[Arc<CommandStream>]) -> Result<(), vk::Result> {
        let begun = Instant::now();
        self.wait_for_pipelines(lists);
        let waits = begun.elapsed();
        self.place_described_textures();
        let placing = begun.elapsed() - waits;
        let stand_in = if hooks::content_filter().is_some() && self.neutral_texture().is_some() {
            *self.neutral.lock().unwrap_or_else(PoisonError::into_inner)
        } else {
            None
        };
        let mut exec = self.exec.lock().unwrap_or_else(PoisonError::into_inner);
        let locked = begun.elapsed();
        let regions = crate::resource::host::RegionCache::begin();
        self.drain_releases();
        exec.spill.reset();
        let filter = hooks::content_filter();
        let mut resources = self.resources();
        let locking = locked - waits - placing;
        let resource_lock = begun.elapsed() - locked;
        let materializing = Instant::now();
        crate::resource::image::gather_uploads();
        self.materialize_used(&mut resources, lists);
        self.refresh_placed_textures(&resources, lists);
        let materialize = materializing.elapsed();
        let hosting = Instant::now();
        let mut host_writes = std::mem::take(
            &mut *self
                .pending_writes
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        host_writes.sort_unstable();
        host_writes.dedup_by(|next, kept| {
            let overlaps = next.0 <= kept.0 + kept.1;
            if overlaps {
                kept.1 = kept.1.max(next.0 + next.1 - kept.0);
            }
            overlaps
        });
        let queued = {
            let mut space = resources.space();
            let queued = space.apply_host_writes();
            for &(va, len) in &host_writes {
                space.mark_dirty(va, len);
            }
            queued
        };
        let mut ranges: Vec<(u64, u64)> = host_writes
            .iter()
            .map(|&(va, len)| (va, va + len))
            .collect();
        ranges.extend(queued);
        let uploads = std::mem::take(
            &mut *self
                .pending_uploads
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        for id in uploads {
            if let Err(e) = resources.ensure_image(id)
                && !matches!(
                    e,
                    crate::resource::ResourceError::Unmapped(_)
                        | crate::resource::ResourceError::Unknown(_)
                )
            {
                com::note_once(format!(
                    "texels of a texture viewed from an address were not read: {e}"
                ));
            }
        }
        let host = hosting.elapsed();
        let rewriting = Instant::now();
        resources.refresh_written_in(&ranges);
        let written_in = rewriting.elapsed();
        resources.refresh_small();
        resources.refresh_partial();
        let small = rewriting.elapsed() - written_in;
        let handles = resources.space().handles().clone();
        let rewritten = rewriting.elapsed();
        let flushed = rewritten - written_in - small;
        if let Some(filter) = &filter {
            self.filter_uploads(filter, &resources, lists);
        }
        let mut mark = Instant::now();
        let prepare = mark.duration_since(begun);
        let context = Context {
            asm: self,
            resources: &resources,
            filter,
            tables: RefCell::default(),
        };
        let mut spare = std::mem::take(&mut exec.spare);
        let converted: Vec<Converted> = lists
            .iter()
            .map(|list| bridge::convert_reusing(list, &context, spare.pop().unwrap_or_default()))
            .collect();
        drop(context);
        let convert = lap(&mut mark);
        let commands: usize = converted.iter().map(|c| c.commands.len()).sum();
        {
            let hidden = hooks::content_filter();
            let swap = |texture: &Resource| -> Option<ResourceId> {
                let (filter, neutral) = (hidden.as_ref()?, stand_in?);
                if texture.id == neutral {
                    return None;
                }
                filter.on_first_use(FilterId(u64::from(texture.id)), || texture.placed_bytes());
                (filter.on_bind_texture(texture.address) == Verdict::NeutralTexture)
                    .then_some(neutral)
            };
            let mut descriptors = self.descriptors();
            self.bindless
                .update(&mut descriptors, &resources, &self.views, &swap)?;
        }
        let bindless = lap(&mut mark);
        if let Some(filter) = hooks::content_filter() {
            hooks::note_content_filter(&filter);
        }
        let writes = merge_ranges(
            converted
                .iter()
                .flat_map(|c| c.writes.iter().copied())
                .collect(),
        );
        let (pool, fence, first_chunk) = (exec.pool, exec.fence, exec.first_chunk);
        let spill: &mut dyn SpillAllocator = &mut exec.spill;
        let mut space = resources.space();
        let hot = std::mem::take(
            &mut *self
                .pending_hot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for &(start, len) in writes.iter().chain(&hot) {
            space.mark_hot(start, len);
        }
        space.verify_reads(&buffer_reads(&converted, &hot));
        let backing = space.backing();
        let layout = self.pipelines.layout;
        let set = self.bindless.set;
        let arena = Arena {
            buffer: space.buffer(),
            device_address: space.heap_base(),
        };
        let memory = lap(&mut mark);
        let mut report = Vec::new();
        let mut submission = Submission::new(self, pool);
        let mut uploaded = 0;
        let (mut downloaded, mut declared) = (0u64, 0u64);
        drop(regions);
        let recording = Instant::now();
        // Taken only now: textures first named by the conversion and the descriptor tables go up with the rest.
        let gathered = crate::resource::image::take_gathered();
        let mut staging = None;
        let sent = (|| -> Result<(), vk::Result> {
            let mut cb = submission.begin()?;
            match crate::resource::image::record_gathered(&handles, cb, gathered) {
                Ok(kept) => staging = kept,
                Err(e) => com::note_once(format!(
                    "textures read from memory could not be uploaded: {e}"
                )),
            }
            self.record_initial_states(&resources, cb);
            crate::execute::gpu_timer::start(&self.gpu.ctx.device, &self.gpu.ctx.properties, cb);
            let at = crate::execute::gpu_timer::begin(&self.gpu.ctx.device, cb, || {
                "uploads of game memory".to_string()
            });
            uploaded = space.record_uploads(cb);
            crate::execute::gpu_timer::end(&self.gpu.ctx.device, cb, at);
            for list in &converted {
                let env = ReplayEnv {
                    arena,
                    layout,
                    bindless: Some(set),
                    spill: Some(&mut *spill),
                };
                let out = Replayer::new(&self.gpu.ctx, env, cb).record_chunked(
                    &list.commands,
                    first_chunk,
                    &mut |old| Ok(submission.cut(old)?),
                );
                cb = out.cb;
                if let Some(e) = submission.broken {
                    return Err(e);
                }
                match out.result {
                    Ok(r) => report.extend(r.notes),
                    Err(e) => com::note_once(format!("a list could not be replayed: {e}")),
                }
            }
            if backing == Backing::Mirrored {
                for (start, len) in &writes {
                    downloaded += space.record_downloads(cb, *start, *len);
                    declared += *len;
                }
            }
            submission.finish(cb, fence)
        })();
        let record = recording
            .elapsed()
            .saturating_sub(submission.end + submission.submit);
        if let Err(e) = sent {
            drop(space);
            drop(resources);
            drop(submission);
            if let Some(staging) = staging {
                staging.give_back(&handles);
            }
            for note in report {
                com::note_once(note);
            }
            return Err(e);
        }
        let mut mark = Instant::now();
        submission.wait(fence)?;
        // The commands hold the pipelines they bind: the last owner of one (a quick build an optimized build
        // replaced) destroys it when they are freed, which must wait until the GPU is done with it.
        for mut list in converted {
            list.commands.clear();
            list.writes.clear();
            if list.commands.capacity() <= MAX_SPARE_COMMANDS {
                spare.push(list);
            }
        }
        spare.truncate(MAX_SPARE);
        exec.spare = spare;
        if let Some(staging) = staging {
            staging.give_back(&handles);
        }
        let gpu = lap(&mut mark);
        crate::execute::gpu_timer::finish(&self.gpu.ctx.device, gpu.as_secs_f64() * 1e3);
        drop(space);
        let finishing = Instant::now();
        let sweep = self.track_texture_use(&mut resources);
        let feedback = finishing.elapsed();
        crate::resource::dump::maybe(&resources);
        resources.check_stale();
        let stale = finishing.elapsed() - feedback;
        drop(resources);
        for note in report {
            com::note_once(note);
        }
        let (ended, submitted) = (submission.end, submission.submit);
        drop(submission);
        let reclaiming = Instant::now();
        {
            let resources = self.resources();
            resources.release_detiled();
            resources.space().reclaim();
        }
        self.gpu.handles.budget.tick();
        let reclaim = reclaiming.elapsed();
        let finish = lap(&mut mark);
        let t = &mut exec.timings;
        t.submissions += 1;
        t.prepare += prepare;
        t.convert += convert;
        t.bindless += bindless;
        t.memory += memory;
        t.record += record;
        t.end += ended;
        t.submit += submitted;
        t.gpu += gpu;
        t.finish += finish;
        t.uploaded += uploaded;
        t.downloaded += downloaded;
        t.declared += declared;
        t.waits += waits;
        t.placing += placing;
        t.materialize += materialize;
        t.rewritten += rewritten;
        t.locking += locking;
        t.resource_lock += resource_lock;
        t.host += host;
        t.feedback += feedback;
        t.sweep += sweep;
        t.stale += stale;
        t.reclaim += reclaim;
        t.written_in += written_in;
        t.small += small;
        t.flushed += flushed;
        t.commands += commands as u64;
        t.total += begun.elapsed();
        let noted = *exec.timings_noted.get_or_insert_with(Instant::now);
        if noted.elapsed() >= TIMINGS_EVERY {
            exec.timings_noted = Some(Instant::now());
            com::note_once(format!("submissions: {}", exec.timings.take().summary()));
            com::note(commit_line(&self.gpu.handles.budget.counters()));
        }
        Ok(())
    }
}

/// How long a submission waits for its compute pipelines: `LEONIDA_COMPUTE_WAIT_MS` (default 50), or `wait` for as
/// long as they take. With the pipeline cache warm a build is a load of tens of milliseconds; 250 let a submission
/// stand a quarter of a second for one, and the world's frames stalled on them.
fn compute_wait() -> Option<Duration> {
    static WAIT: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *WAIT.get_or_init(|| match std::env::var("LEONIDA_COMPUTE_WAIT_MS") {
        Ok(v) if v.trim() == "wait" => None,
        Ok(v) => Some(Duration::from_millis(v.trim().parse().unwrap_or(50))),
        Err(_) => Some(Duration::from_millis(50)),
    })
}

/// How long a submission waits for its graphics pipelines: `LEONIDA_PIPELINE_WAIT_MS` (default 8), or `wait` for
/// as long as they take.
fn graphics_wait() -> Option<Duration> {
    static WAIT: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *WAIT.get_or_init(|| match std::env::var("LEONIDA_PIPELINE_WAIT_MS") {
        Ok(v) if v.trim() == "wait" => None,
        Ok(v) => Some(Duration::from_millis(v.trim().parse().unwrap_or(8))),
        Err(_) => Some(Duration::from_millis(8)),
    })
}
