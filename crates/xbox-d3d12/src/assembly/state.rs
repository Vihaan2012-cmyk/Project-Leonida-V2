//! `Assembly`: everything one console device is made of, built over one Vulkan device.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use ash::vk;
use shader_translate::FloatMode;

use super::arena::{CodeArena, SpillRing, UploadArena};
use super::bindless::Bindless;
use super::executor::AssemblyExecutor;
use super::frames::{AssemblyFrames, PacerPolicy};
use super::gpu::{Gpu, GpuConfig, GpuError};
use super::hooks::{self, Translator};
use super::pipelines::{self, PipelinesSeen, Service, SharedBuilder};
use super::timeline::VkTimelines;
use super::views::ViewCache;
use crate::com;
use crate::compile_queue::DrawPolicy;
use crate::descriptor::Descriptors;
use crate::device::{DeviceCore, Integration};
use crate::heap::console::{ConsolePlacement, HeapAllocator, NoAllocator};
use crate::heap::{HeapPlacement, Placed, ResourcesLow};
use crate::memory::{self, AddressSpace, Config, MemoryError, SyncPolicy};
use crate::pacing::{FrameLimit, Pacer};
use crate::pipeline::shaders::ShaderSource;
use crate::pipeline::{DirectTranslation, PipelineCache, PipelineEnv, PipelineError};
use crate::present::vulkan::OffscreenTarget;
use crate::present::{
    PresentConfig, PresentError, Presentation, VulkanBackend, WindowMode, WindowOptions,
};
use crate::resource::desc::ResourceDesc;
use crate::resource::{ResourceId, Resources};

#[derive(Debug, thiserror::Error)]
pub enum AssemblyError {
    #[error("{0}")]
    Gpu(#[from] GpuError),
    #[error("address space: {0}")]
    Memory(#[from] MemoryError),
    #[error("Vulkan: {0}")]
    Vulkan(#[from] vk::Result),
    #[error("pipelines: {0}")]
    Pipeline(#[from] PipelineError),
    #[error("presentation: {0}")]
    Present(#[from] PresentError),
}

/// Where frames go.
#[derive(Debug, Clone)]
pub enum Output {
    /// A window of the layer's own, with a swap chain.
    Window(WindowOptionsConfig),
    /// An offscreen image of this size, which tests read back.
    Offscreen(u32, u32),
}

/// `WindowOptions` without the title string's lifetime worries: what the runtime chooses about the window.
#[derive(Debug, Clone)]
pub struct WindowOptionsConfig {
    pub title: String,
    pub size: (u32, u32),
    pub borderless: bool,
    pub hotkeys: bool,
}

impl Default for WindowOptionsConfig {
    fn default() -> Self {
        let d = WindowOptions::default();
        WindowOptionsConfig {
            title: d.title,
            size: d.size,
            borderless: false,
            hotkeys: d.hotkeys,
        }
    }
}

impl From<&WindowOptionsConfig> for WindowOptions {
    fn from(c: &WindowOptionsConfig) -> WindowOptions {
        WindowOptions {
            title: c.title.clone(),
            size: c.size,
            mode: if c.borderless {
                WindowMode::Borderless
            } else {
                WindowMode::Windowed
            },
            hotkeys: c.hotkeys,
            ..WindowOptions::default()
        }
    }
}

#[derive(Debug, Clone)]
pub struct AssemblyConfig {
    pub output: Output,
    pub present: PresentConfig,
    pub frame_limit: FrameLimit,
    pub pipeline_cache: Option<PathBuf>,
    /// The log of pipelines the title created, replayed at start so the next session finds them built. `None`
    /// records and replays nothing.
    pub pipelines_seen: Option<PipelinesSeen>,
    /// What a draw does when its pipeline is still being built.
    pub draw_policy: DrawPolicy,
    /// Threads that build pipelines; `None` leaves two processors to the game.
    pub pipeline_workers: Option<usize>,
    /// Build each pipeline when the game creates it rather than when a draw first uses it
    /// (`LEONIDA_PIPELINE_PREFETCH=1`): see `ServiceConfig::prefetch`.
    pub pipeline_prefetch: bool,
    /// Build the pipelines `pipelines_seen` logged in earlier sessions at start (`LEONIDA_PIPELINE_WARM=1`).
    pub pipeline_replay: bool,
    pub gpu: GpuConfig,
    /// Make the `XMem*` shims report the game's memory to this device's address space.
    pub memory_hooks: bool,
}

impl AssemblyConfig {
    /// A window, the frame limit set with `set_frame_limit` and `LEONIDA_GPU` and `LEONIDA_VALIDATION`.
    pub fn windowed() -> AssemblyConfig {
        AssemblyConfig {
            output: Output::Window(WindowOptionsConfig::default()),
            present: PresentConfig::default(),
            frame_limit: super::frame_limit(),
            pipeline_cache: std::env::var_os("LEONIDA_PIPELINE_CACHE").map(PathBuf::from),
            pipelines_seen: std::env::var_os("LEONIDA_PIPELINES_SEEN").map(PipelinesSeen::beside),
            draw_policy: DrawPolicy::Wait,
            pipeline_workers: None,
            pipeline_prefetch: std::env::var("LEONIDA_PIPELINE_PREFETCH").is_ok_and(|v| v == "1"),
            pipeline_replay: std::env::var("LEONIDA_PIPELINE_WARM").is_ok_and(|v| v == "1"),
            gpu: GpuConfig::from_env(true),
            memory_hooks: true,
        }
    }

    /// An offscreen target, for tests and tools.
    pub fn offscreen(width: u32, height: u32) -> AssemblyConfig {
        AssemblyConfig {
            output: Output::Offscreen(width, height),
            gpu: GpuConfig::from_env(false),
            memory_hooks: false,
            ..AssemblyConfig::windowed()
        }
    }
}

/// Where the time of `Assembly::execute` went, summed over the submissions since the last `take`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ExecTimings {
    pub submissions: u32,
    /// Waiting for pipeline builds and finding the textures the title wrote.
    pub prepare: Duration,
    /// Command streams to replay commands, through the resolver.
    pub convert: Duration,
    pub bindless: Duration,
    /// Merging the ranges the GPU writes and gathering the address space's dirty memory into uploads.
    pub memory: Duration,
    /// The replay of the commands into the command buffer, uploads and downloads included.
    pub record: Duration,
    /// Ending the command buffer.
    pub end: Duration,
    /// The queue submission call.
    pub submit: Duration,
    /// Waiting for the fence: the GPU's run of the work.
    pub gpu: Duration,
    /// Releasing detiled memory and reclaiming after the GPU is done.
    pub finish: Duration,
    pub total: Duration,
    /// Bytes of game memory copied to the GPU's side at the start of submissions.
    pub uploaded: u64,
    /// Bytes shaders may write that were copied back to game memory after submissions, of `declared` bytes the
    /// views they wrote through cover.
    pub downloaded: u64,
    pub declared: u64,
    /// The parts of `prepare`: pipeline waits, placing textures for descriptors, making deferred images, and
    /// reading written textures again.
    pub waits: Duration,
    pub placing: Duration,
    pub materialize: Duration,
    pub rewritten: Duration,
    /// Also in `prepare`: waiting for the executor's and the resources' locks, and applying the host's writes with
    /// the textures viewed from addresses.
    pub locking: Duration,
    pub resource_lock: Duration,
    pub host: Duration,
    /// The parts of `finish`: reading which textures programs used, checking textures for stale texels, and
    /// releasing what the submission no longer needs.
    pub feedback: Duration,
    /// Also in `feedback`: finding idle textures and letting their images go.
    pub sweep: Duration,
    pub stale: Duration,
    pub reclaim: Duration,
    /// The parts of `rewritten`: textures over written memory, small textures whose texels changed, and the
    /// uploads of the texels read.
    pub written_in: Duration,
    pub small: Duration,
    pub flushed: Duration,
    /// Replay commands recorded.
    pub commands: u64,
}

impl ExecTimings {
    pub fn take(&mut self) -> ExecTimings {
        std::mem::take(self)
    }

    /// Each part's average time per submission, in milliseconds.
    pub fn summary(&self) -> String {
        let n = self.submissions.max(1);
        let (made, read) = crate::resource::store::take_texture_times();
        let (gpu_hits, host_hits) = crate::resource::store::take_written_hits();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0 / f64::from(n);
        format!(
            "{} submissions, ms each: prepare {:.2}, convert {:.2}, bindless {:.2}, memory {:.2}, record {:.2}, \
             end {:.2}, submit {:.2}, gpu {:.2}, finish {:.2}, total {:.2}; uploads {:.1} MiB each, copied back {:.1} MiB of {:.1} MiB views written through; textures read from memory {:.1} each;              of prepare: pipeline waits {:.2}, placing {:.2}, making images {:.2}, written textures {:.2}, executor lock {:.2}, resources lock {:.2}, host writes {:.2};              of finish: feedback {:.2} (of it sweep {:.2}), stale texels {:.2}, reclaim {:.2};              texture images made {:.2}, texels read {:.2};              of written textures: over written memory {:.2}, small {:.2}, uploads {:.2}; textures made again over GPU writes {:.1} and host writes {:.1} each, {} waiting stale until used, most: {}; {:.0} commands each",
            self.submissions,
            ms(self.prepare),
            ms(self.convert),
            ms(self.bindless),
            ms(self.memory),
            ms(self.record),
            ms(self.end),
            ms(self.submit),
            ms(self.gpu),
            ms(self.finish),
            ms(self.total),
            self.uploaded as f64 / f64::from(n) / (1 << 20) as f64,
            self.downloaded as f64 / f64::from(n) / (1 << 20) as f64,
            self.declared as f64 / f64::from(n) / (1 << 20) as f64,
            crate::resource::store::take_texture_reads() as f64 / f64::from(n),
            ms(self.waits),
            ms(self.placing),
            ms(self.materialize),
            ms(self.rewritten),
            ms(self.locking),
            ms(self.resource_lock),
            ms(self.host),
            ms(self.feedback),
            ms(self.sweep),
            ms(self.stale),
            ms(self.reclaim),
            ms(made),
            ms(read),
            ms(self.written_in),
            ms(self.small),
            ms(self.flushed),
            gpu_hits as f64 / f64::from(n),
            host_hits as f64 / f64::from(n),
            crate::resource::store::stale_left(),
            crate::resource::store::take_remade(),
            self.commands as f64 / f64::from(n),
        )
    }
}

/// What one submission works with at a time.
pub struct ExecState {
    pub pool: vk::CommandPool,
    pub fence: vk::Fence,
    pub spill: SpillRing,
    pub timings: ExecTimings,
    /// When `timings` was last noted and emptied.
    pub timings_noted: Option<std::time::Instant>,
    /// Commands in the first command buffer of a long list, which is submitted while the rest is recorded; the
    /// ones after it take twice as many each. `usize::MAX` records a submission into one buffer.
    pub first_chunk: usize,
    /// The replay command vectors of the last submission, emptied, for the next one to fill.
    pub(super) spare: Vec<super::bridge::Converted>,
}

/// Textures sampled from memory no resource object covers (`Assembly::place_address_texture`).
#[derive(Default)]
pub(super) struct AddressTextures {
    /// By address: the description last seen there and the texture placed for it, or none when a resource of the
    /// title's covers the address or the texture could not be made.
    pub by_address: HashMap<u64, (ResourceDesc, Option<ResourceId>)>,
    /// The textures placed.
    pub placed: std::collections::HashSet<ResourceId>,
}

pub struct Assembly {
    pub gpu: Arc<Gpu>,
    pub resources: Arc<Mutex<Resources>>,
    pub descriptors: Mutex<Descriptors>,
    pub views: ViewCache,
    pub bindless: Bindless,
    pub pipelines: Arc<PipelineEnv>,
    /// Builds the pipelines the title creates on worker threads.
    pub pipeline_service: Service,
    pub code: Arc<CodeArena>,
    pub upload: Arc<UploadArena>,
    pub exec: Mutex<ExecState>,
    pub presentation: Arc<Presentation>,
    pub pacer: Arc<Pacer>,
    pub core: OnceLock<Arc<DeviceCore>>,
    pub(super) scans: Mutex<HashMap<u64, Instant>>,
    pub(super) neutral: Mutex<Option<ResourceId>>,
    pub(super) uploaded: Mutex<std::collections::HashSet<ResourceId>>,
    pub(super) latest_token: std::sync::atomic::AtomicU64,
    /// Ranges constant buffer views were made over since the last submission, marked hot by the next one: the
    /// resource lock they would otherwise take is held through each submission's GPU wait, and the title makes
    /// views on its UI and render threads every frame.
    pub(super) pending_hot: Mutex<Vec<(u64, u64)>>,
    /// The initial states of images made since the last submission, recorded at its start: each took a submission
    /// and a wait of its own under the executor's lock, and the world's streaming made thousands.
    pub(super) pending_transitions: Mutex<Vec<(ResourceId, crate::execute::ImageRef, u32)>>,
    /// Game memory Leonida's own code wrote for the title since the last submission (`host_wrote`), marked dirty
    /// by the next one before the images of detiled textures there are made again.
    pub(super) pending_writes: Mutex<Vec<(u64, u64)>>,
    /// Resources the title let go, let go at the start of the next submission (`release_resource`).
    pub(super) pending_releases: Mutex<Vec<ResourceId>>,
    /// The textures views from addresses named (`place_address_texture`), by address: the description seen there
    /// and the texture this layer placed for it, or none when a resource of the title's covers the address.
    pub(super) address_textures: Mutex<AddressTextures>,
    /// Textures placed for views from addresses whose texels the next submission reads.
    pub(super) pending_uploads: Mutex<Vec<ResourceId>>,
}

/// Places each descriptor heap as `inner` says and keeps the resource step's own addresses out of it.
struct NotingPlacement {
    inner: Arc<dyn HeapPlacement>,
    resources: Arc<Mutex<Resources>>,
}

impl HeapPlacement for NotingPlacement {
    fn place(&self, bytes: usize, shader_visible: bool) -> Option<Placed> {
        let placed = self.inner.place(bytes, shader_visible)?;
        self.resources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .note_game_range(placed.cpu, bytes as u64);
        Some(placed)
    }
}

/// The address space at the largest size the GPU takes: the default, and when the driver cannot back a window that
/// large (an RTX 4060 refuses 2^40 bytes with out of device memory) the next powers of two below.
fn open_address_space(gpu: &Gpu) -> Result<AddressSpace, MemoryError> {
    let mut last = None;
    for size in [
        None,
        Some(1u64 << 39),
        Some(1 << 38),
        Some(1 << 37),
        Some(1 << 36),
    ] {
        match AddressSpace::new(
            gpu.handles.clone(),
            Config {
                size,
                ..Config::default()
            },
        ) {
            Ok(space) => {
                let (_, len) = space.window();
                if len < shader_translate::WINDOW_LIMIT {
                    com::note(format!(
                        "the GPU took a window of {} GiB, less than the {} GiB translated programs may read",
                        len >> 30,
                        shader_translate::WINDOW_LIMIT >> 30
                    ));
                }
                return Ok(space);
            }
            Err(e @ MemoryError::Vulkan(_)) => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.expect("the loop ran"))
}

impl Assembly {
    pub fn build(config: &AssemblyConfig) -> Result<Arc<Assembly>, AssemblyError> {
        Self::build_with(config, |env| env)
    }

    /// As `build`, with the pipeline builder the service uses made from the device's `PipelineEnv` by `wrap`.
    pub fn build_with(
        config: &AssemblyConfig,
        wrap: impl FnOnce(Arc<PipelineEnv>) -> SharedBuilder,
    ) -> Result<Arc<Assembly>, AssemblyError> {
        Self::build_with_source(
            config,
            Arc::new(DirectTranslation::new(FloatMode::default())),
            wrap,
        )
    }

    /// As `build_with`, with the shader translation `source` instead of the direct one: tests and benchmarks that
    /// bring their own shaders.
    pub fn build_with_source(
        config: &AssemblyConfig,
        source: Arc<dyn ShaderSource>,
        wrap: impl FnOnce(Arc<PipelineEnv>) -> SharedBuilder,
    ) -> Result<Arc<Assembly>, AssemblyError> {
        let gpu = Arc::new(Gpu::create(&config.gpu)?);
        gpu.handles.budget.set_note(com::note);
        gpu.handles.budget.announce();
        let space = Arc::new(Mutex::new(open_address_space(&gpu)?));
        if config.memory_hooks {
            memory::hooks::install_address_space(space.clone());
        }
        let resources = Arc::new(Mutex::new(Resources::shared(space)));
        let device = gpu.ctx.device.clone();
        let bindless = Bindless::new(&gpu)?;
        let code = Arc::new(CodeArena::new(resources.clone()));
        let cache = PipelineCache::open(&gpu.ctx, config.pipeline_cache.as_deref())?;
        let mut pipelines = PipelineEnv::new(
            gpu.ctx.clone(),
            bindless.layout,
            cache,
            source,
            code.clone(),
        )?;
        pipelines.note = Arc::new(|text| com::note_once(text.to_string()));
        let pipelines = Arc::new(pipelines);
        let pipeline_service = pipelines::start(
            config.pipelines_seen.as_ref(),
            config.pipeline_workers,
            config.pipeline_prefetch,
            config.pipeline_replay,
            config.draw_policy,
            wrap(pipelines.clone()),
        );
        let pacer = Arc::new(Pacer::new(config.frame_limit));
        let policy = Arc::new(PacerPolicy::new(pacer.clone()));
        let mut presentation = match &config.output {
            Output::Window(options) => {
                Presentation::open_window(&gpu.vulkan, options.into(), policy, config.present)?
            }
            Output::Offscreen(width, height) => {
                let target = OffscreenTarget::new(
                    &gpu.vulkan,
                    (*width, *height),
                    vk::Format::R8G8B8A8_UNORM,
                    false,
                )?;
                let backend = VulkanBackend::offscreen(&gpu.vulkan, target)?;
                Presentation::new(Box::new(backend), policy, config.present)
            }
        };
        presentation.set_notes(Box::new(|text| com::note_once(text.to_string())));
        if let Some(window) = presentation.window() {
            let translator = Mutex::new(Translator);
            window.set_motion_sink(Box::new(hooks::forward_motion));
            window.set_event_sink(Box::new(move |event| {
                let translated = translator
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .translate(event);
                if let Some(event) = translated {
                    hooks::forward(event);
                }
            }));
        }
        let (width, height) = match &config.output {
            Output::Window(o) => o.size,
            Output::Offscreen(w, h) => (*w, *h),
        };
        presentation.set_topology(crate::present::DisplayTopology::from_vulkan(
            &gpu.vulkan,
            width,
            height,
        ));
        // SAFETY: plain create calls on the live device; they live as long as the assembly, which is the process.
        let exec = unsafe {
            ExecState {
                pool: device.create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(gpu.ctx.family)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )?,
                fence: device.create_fence(&vk::FenceCreateInfo::default(), None)?,
                spill: SpillRing::new(&resources),
                timings: ExecTimings::default(),
                timings_noted: None,
                first_chunk: super::executor::FIRST_CHUNK,
                spare: Vec::new(),
            }
        };
        Ok(Arc::new(Assembly {
            views: ViewCache::new(device),
            gpu,
            upload: Arc::new(UploadArena::new(resources.clone())),
            resources,
            descriptors: Mutex::new(Descriptors::new()),
            bindless,
            pipelines,
            pipeline_service,
            code,
            exec: Mutex::new(exec),
            presentation: Arc::new(presentation),
            pacer,
            core: OnceLock::new(),
            scans: Mutex::new(HashMap::new()),
            neutral: Mutex::new(None),
            uploaded: Mutex::new(std::collections::HashSet::new()),
            pending_hot: Mutex::new(Vec::new()),
            pending_transitions: Mutex::new(Vec::new()),
            pending_writes: Mutex::new(Vec::new()),
            pending_releases: Mutex::new(Vec::new()),
            address_textures: Mutex::new(AddressTextures::default()),
            pending_uploads: Mutex::new(Vec::new()),
            latest_token: std::sync::atomic::AtomicU64::new(0),
        }))
    }

    /// What `create_device` takes: every trait of the device implemented by the real parts. `allocator` is the
    /// title's allocation hook (the XMem layer), or `NoAllocator` while it is not wired.
    pub fn integration_with(self: &Arc<Self>, allocator: Arc<dyn HeapAllocator>) -> Integration {
        let low = Arc::new(ResourcesLow::new(
            self.resources.clone(),
            SyncPolicy::WriteWatch,
        ));
        let placement = Arc::new(NotingPlacement {
            inner: Arc::new(ConsolePlacement::new(allocator, low)),
            resources: self.resources.clone(),
        });
        Integration {
            executor: Arc::new(AssemblyExecutor::new(self.clone())),
            timelines: Arc::new(VkTimelines::new(self.gpu.ctx.device.clone())),
            placement,
            frame_events: Arc::new(AssemblyFrames::new(self.clone())),
            upload: self.upload.clone(),
            display: Arc::new(crate::display::PresentedDisplay::new(
                self.presentation.clone(),
            )),
            device_methods: super::devmethods::table(),
            queue_methods: super::frames::queue_table(),
            list_methods: Vec::new(),
        }
    }

    pub fn integration(self: &Arc<Self>) -> Integration {
        self.integration_with(Arc::new(NoAllocator))
    }

    pub fn resources(&self) -> std::sync::MutexGuard<'_, Resources> {
        self.resources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn descriptors(&self) -> std::sync::MutexGuard<'_, Descriptors> {
        self.descriptors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The offscreen target's pixels, when frames go to one.
    pub fn offscreen_pixels(&self) -> Option<Vec<u8>> {
        self.presentation
            .with_backend::<VulkanBackend<OffscreenTarget>, _>(|b| b.target.read_pixels().ok())
            .flatten()
    }
}

static REGISTRY: RwLock<Vec<(usize, Arc<Assembly>)>> = RwLock::new(Vec::new());
static CURRENT: RwLock<Option<Arc<Assembly>>> = RwLock::new(None);

/// Remembers which assembly a device made by `create_device` belongs to.
pub fn register(core: &Arc<DeviceCore>, assembly: &Arc<Assembly>) {
    let _ = assembly.core.set(core.clone());
    REGISTRY
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .push((Arc::as_ptr(core) as usize, assembly.clone()));
}

/// A device object was destroyed, so every object it made is gone: when it was the assembly's last device, the
/// pipeline service stops recording and writes the pipeline cache.
pub(crate) fn device_released(core: &Arc<DeviceCore>) {
    let key = Arc::as_ptr(core) as usize;
    let last = {
        let mut registry = REGISTRY.write().unwrap_or_else(PoisonError::into_inner);
        let Some(at) = registry.iter().position(|(k, _)| *k == key) else {
            return;
        };
        let (_, assembly) = registry.remove(at);
        let remaining = registry.iter().any(|(_, a)| Arc::ptr_eq(a, &assembly));
        (!remaining).then_some(assembly)
    };
    if let Some(assembly) = last {
        assembly.pipeline_service.shutdown();
    }
}

/// The assembly behind a device object.
///
/// # Safety
/// `device` is a device object made by `create_device`.
pub unsafe fn assembly_of(device: *mut std::ffi::c_void) -> Option<Arc<Assembly>> {
    // SAFETY: as the caller promises.
    let key = Arc::as_ptr(unsafe { crate::device::device_core(device) }) as usize;
    REGISTRY
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, a)| a.clone())
}

pub fn set_current(assembly: Option<Arc<Assembly>>) {
    *CURRENT.write().unwrap_or_else(PoisonError::into_inner) = assembly;
}

pub fn current() -> Option<Arc<Assembly>> {
    CURRENT
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Tells the device that Leonida's own code wrote `va..va + len` of the title's memory on the title's behalf, as
/// the movie player does into the frame textures it fills. Neither the write watch nor the title reports those
/// writes, and a texture only sampled is otherwise made into an image once. Cheap: the range is queued for the
/// next submission, which takes no lock this call would wait on.
pub fn host_wrote(va: u64, len: u64) {
    if len == 0 {
        return;
    }
    if let Some(assembly) = current() {
        assembly
            .pending_writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((va, len));
    }
}
