//! A clip's picture through its Veylvik composition, for Klipp's renderer:
//! [`Compositor::source`] wraps the viewer's or the export's frame source,
//! and a clip that names a composition gets its frame from Veylvik, its own
//! frame from that source as the footage. Every other clip, and everything
//! else the renderer asks, goes to the source as it was.
//!
//! The composition's time is its media's: time 0 is the media's first
//! frame, so a trim shows more or less of it. Veylvik renders it at its own
//! size and Klipp fits the picture into the frame as it fits any media's,
//! then grades it and adds its effects on top.
//!
//! A composition that can't be read or rendered shows the clip's media as
//! it is, said once in the log.
//!
//! A composition is made ready on a thread of its own the first time a
//! clip shows it: read, its sources found and its kernels compiled, which
//! can take a driver many seconds. Meanwhile a live render (the viewer)
//! shows the clip's media and [`preparing`] says so; any other render (an
//! export, a still) waits for it. Once one is ready, [`revision`] moves on,
//! so what showed the media draws the frame again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use klipp_compose::{FrameSource, GpuPixels, SourceFrame, SourcePixels};
use klipp_core::{MediaId, WorkingColorspace};
use klipp_nodes::frame_context::GpuFramePixels;
use klipp_timeline::{Clip, CompositionId};
use veylvik_document::{Composition, Time};

use crate::host_key::HostKey;
use crate::{mix, working_pixels, ClipFootage, ClipSource, HostSource, KlippHost, Renderer, SourceInfo};

/// The project's compositions, by id: each file's bytes (as
/// `klipp_project::compositions::Compositions`).
pub type Compositions = BTreeMap<CompositionId, Arc<[u8]>>;

/// The key under which a composition finds its clip's own media: what a
/// composition made for a clip names its footage by.
pub const CLIP_MEDIA_KEY: &str = "clip";

/// The key under which a composition finds what is below its clip in the
/// frame Klipp renders: the tracks under it, composited. A composition
/// that names it is drawn over them.
pub const BELOW_KEY: &str = "below";

/// Footage frames a composition keeps of one clip's media.
const FOOTAGE_BUDGET: u64 = 256 << 20;

/// Clip sources kept at once; the oldest goes past it.
const LIVE_MAX: usize = 16;

/// How long a render that waits waits for a composition to be ready
/// before it shows the media and says why.
const PREPARE_WAIT: Duration = Duration::from_secs(300);

/// The least time between two starts of a failed renderer.
const RENEW_EVERY: Duration = Duration::from_secs(5);

/// Veylvik's renderer on Klipp's device, and the compositions it shows.
pub struct Compositor {
    /// Swapped for a new one when it fails on the GPU ([`Self::renderer`]).
    renderer: Mutex<Arc<Renderer>>,
    adapter: wgpu::AdapterInfo,
    /// How many times the renderer was started again after a GPU failure.
    renewals: AtomicU64,
    /// When it was last started again: a GPU still out of memory is not
    /// tried more than once every [`RENEW_EVERY`].
    renewed_at: Mutex<Option<Instant>>,
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    state: Mutex<State>,
    /// Told when a composition being prepared is ready or failed.
    prepared: Condvar,
    renders: AtomicU64,
    /// Pictures Veylvik gave: renders that showed the composition, not
    /// the media in its place.
    composed: AtomicU64,
    bridge: OnceLock<Bridge>,
}

/// Whether a failed renderer is started again now, last started `last`:
/// at once the first time, then not more than once every [`RENEW_EVERY`],
/// so a GPU still out of memory isn't asked for a renderer every frame.
fn time_to_renew(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= RENEW_EVERY)
}

/// Klipp's sRGB bytes to linear floats on the device (`srgb8_to_linear.wgsl`).
struct Bridge {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    lut: wgpu::Buffer,
}

impl Bridge {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("veylvik footage srgb8"), source: wgpu::ShaderSource::Wgsl(include_str!("shaders/srgb8_to_linear.wgsl").into()) });
        let storage = |binding, read_only| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Storage { read_only }, has_dynamic_offset: false, min_binding_size: None },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("veylvik footage srgb8"),
            entries: &[
                storage(0, true),
                storage(1, false),
                storage(2, true),
                wgpu::BindGroupLayoutEntry { binding: 3, visibility: wgpu::ShaderStages::COMPUTE, ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None }, count: None },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some("veylvik footage srgb8"), bind_group_layouts: &[Some(&layout)], immediate_size: 0 });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("veylvik footage srgb8"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        // The tables of Klipp's own expansion, made by it: every byte once.
        let bytes: Vec<u8> = (0..=255u8).flat_map(|b| [b, b, b, b]).collect();
        let linear = klipp_effects::srgb_u8_to_linear_f32_rgba(&bytes);
        let pixels = linear.as_chunks::<4>().0;
        let table: Vec<f32> = pixels.iter().map(|p| p[0]).chain(pixels.iter().map(|p| p[3])).collect();
        // Made, then written through the queue: one mapped at creation is
        // mapped even when the card had no room for it, and reading back
        // the failed mapping panicked the engine thread (seen 11-30 with
        // the card nearly full). Written this way, an out-of-memory buffer
        // is an error the device reports and the next frame recovers from.
        let lut = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("veylvik footage srgb8 table"),
            size: std::mem::size_of_val(table.as_slice()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&lut, 0, bytemuck::cast_slice(&table));
        Self { pipeline, layout, lut }
    }
}

/// A composition's bytes and what reading them gave.
type Parsed = (Arc<[u8]>, Result<Composition, String>);

/// What a render reads its footage from: Klipp's frame at the time
/// rendered and, for a composition that reads other times, Klipp's readers
/// of the clip's other frames. Set for one render only.
type Current = Arc<Mutex<Option<Now>>>;

struct Now {
    index: i64,
    frame: Arc<dyn GpuFramePixels>,
    neighbours: Option<Neighbours>,
    /// Asked for another frame with no readers to give it.
    missed: bool,
    /// What is below the clip in this render, for a composition that
    /// reads it, and its name: a new one each render.
    below: Option<Arc<dyn GpuFramePixels>>,
    below_name: u64,
    /// The scene's clips in play in this render, by their key, for a
    /// composition of a precomposition's clips: named with `below_name`.
    clips: HashMap<String, Arc<dyn GpuFramePixels>>,
}

/// Klipp's readers of a clip's other frames, by clip time (as its own
/// temporal nodes read them): those its viewer holds on the GPU first,
/// else decoded from the file. Either may be missing.
pub(crate) struct Neighbours {
    pub(crate) gpu: Option<klipp_compose::GpuFrameProviderFn>,
    pub(crate) cpu: Option<klipp_compose::LinearFrameProviderFn>,
    /// Where the clip starts in its media, in seconds: clip time 0.
    pub(crate) source_in: f64,
}

/// One frame asked of the compositor.
struct Ask<'a> {
    clip: &'a Clip,
    id: CompositionId,
    secs: f64,
    fps: f64,
    frame: &'a SourceFrame,
    /// The size Klipp renders the frame at: the sequence's, or a part of
    /// it for a smaller preview.
    size: [u32; 2],
    working: WorkingColorspace,
    live: bool,
    /// The media's length in frames, when the source knows it.
    frames: Option<u32>,
    /// Klipp's readers of the clip's other frames, asked for only when the
    /// composition reads other times: with the file's reader too, or only
    /// the frames held on the GPU (opening the file costs every frame).
    neighbours: &'a mut dyn FnMut(Reach) -> Neighbours,
    /// What is below the clip in this render, when the renderer gave it.
    below: Option<&'a SourceFrame>,
    /// For a precomposition: its scene's clips in play, by key, each at
    /// the render's size. Its footage is the scene.
    scene: Option<&'a [(String, SourceFrame)]>,
}

/// How far a composition reads past the frame rendered, as learnt from
/// what it asked for: each render begins with its clip source's.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Reach {
    /// The frame rendered alone.
    Frame,
    /// Frames the viewer holds on the GPU (the one before and after).
    Held,
    /// Any frame, read from the file when not held.
    Files,
}

impl Reach {
    fn wider(self) -> Option<Reach> {
        match self {
            Reach::Frame => Some(Reach::Held),
            Reach::Held => Some(Reach::Files),
            Reach::Files => None,
        }
    }
}

#[derive(Default)]
struct State {
    compositions: Compositions,
    parsed: HashMap<CompositionId, Parsed>,
    live: HashMap<LiveKey, Slot>,
    /// Live keys, oldest first.
    order: Vec<LiveKey>,
    /// Bumped when every media's frames may have changed (a decode setting
    /// of all of them): a frame Veylvik kept is not the same frame any more.
    generation: u64,
    /// What each media's frames are made from, as one number per media
    /// ([`set_media_states`]): one that changes is that media's alone.
    media_states: HashMap<MediaId, u64>,
    /// Each composition's assets folder, where the project keeps it: the
    /// files it names relative to it are read there.
    assets: HashMap<CompositionId, std::path::PathBuf>,
    told: HashSet<CompositionId>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct LiveKey {
    composition: CompositionId,
    media: Option<MediaId>,
    working: WorkingColorspace,
    footage: [u32; 2],
    generation: u64,
    /// The media's state when its clip source was made.
    media_state: u64,
    /// For a live view: its frames of the media are its own (8-bit
    /// streams, proxies), not an export's, so neither is given a picture
    /// made of the other's.
    live: bool,
    /// For a composition that reads what is below its clip: the size of
    /// that picture, the render's.
    below: Option<[u32; 2]>,
    /// For a composition on a precomposition: the size of its scene's
    /// clips' pictures, the render's.
    clips: Option<[u32; 2]>,
}

/// A composition for one clip's media: being made ready, ready, or what
/// stopped it.
enum Slot {
    Preparing,
    Ready(Box<Live>),
    Failed(String),
}

/// Why a render gave no picture: the media is shown instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Declined {
    /// Still being made ready, and the render was live: nothing to say.
    Preparing,
    /// It can't be shown, for this reason.
    Failed(String),
}

impl From<String> for Declined {
    fn from(why: String) -> Self {
        Declined::Failed(why)
    }
}

/// One composition rendering for one clip's media: its frames and Klipp's
/// frame the footage is read from.
struct Live {
    source: ClipSource,
    current: Current,
    fps: f64,
    /// How far it has read: Klipp's readers of the clip's other frames
    /// that go with every render from now on.
    reach: Reach,
    /// The last picture, kept to be written into again once nothing holds it.
    spare: Option<Arc<Composed>>,
    /// The media of Klipp's pool its composition has footage of, each
    /// answered by a decoder of its own: another set needs it made again.
    pool: std::collections::BTreeSet<String>,
    /// The scene's clips it has footage of, for a composition on a
    /// precomposition: another set needs it made again.
    clips: std::collections::BTreeSet<String>,
}

static SHARED: OnceLock<Option<Arc<Compositor>>> = OnceLock::new();

/// Bumped each time a composition is ready or failed: see [`revision`].
static REVISION: AtomicU64 = AtomicU64::new(0);

/// Moves on each time a composition being prepared is ready, or failed: a
/// view that showed a clip's media meanwhile draws it again.
pub fn revision() -> u64 {
    REVISION.load(Ordering::Acquire)
}

/// Whether a composition is being made ready now: what the viewer shows of
/// its clip is the media until then.
pub fn preparing() -> bool {
    matches!(SHARED.get(), Some(Some(c)) if c.preparing())
}

impl Compositor {
    /// Veylvik's renderer on `device`.
    pub fn new(device: Arc<wgpu::Device>, queue: Arc<wgpu::Queue>, adapter: wgpu::AdapterInfo) -> Result<Self, String> {
        let renderer = Self::start(&device, &queue, &adapter)?;
        Ok(Self {
            renderer: Mutex::new(Arc::new(renderer)),
            adapter,
            renewals: AtomicU64::new(0),
            renewed_at: Mutex::new(None),
            device,
            queue,
            state: Mutex::new(State::default()),
            prepared: Condvar::new(),
            renders: Default::default(),
            composed: Default::default(),
            bridge: OnceLock::new(),
        })
    }

    /// A renderer on Klipp's device, set up as Veylvik's editor sets its own.
    fn start(device: &wgpu::Device, queue: &wgpu::Queue, adapter: &wgpu::AdapterInfo) -> Result<Renderer, String> {
        let mut renderer = Renderer::from_device(device.clone(), queue.clone(), adapter.clone()).map_err(|e| e.to_string())?;
        // Veylvik's own limits, as its editor sets them: half the card's
        // memory at most for its buffers, a quarter of that for finished
        // pictures and for drawn shapes. The Veylvik tab draws with this
        // renderer too, so a composition has as much room as in Veylvik.
        match veylvik_io::runtime::RenderLimits::from_env_with_default(None) {
            Ok(limits) => limits.apply(&mut renderer),
            Err(e) => tracing::warn!("Veylvik's render limits not set, its defaults kept: {e}"),
        }
        // Compiled programs kept between runs, in Klipp's cache folder (its
        // clear-cache clears them): a new build of Klipp doesn't compile
        // every kernel again. A device that can't keep them works as before.
        if let Some(folder) = dirs::cache_dir().map(|d| d.join("klipp").join("veylvik-pipelines")) {
            match renderer.use_pipeline_cache(&folder) {
                Ok(kept) => tracing::debug!("Veylvik's compiled programs {} in {}", if kept { "kept" } else { "not kept (the device can't)" }, folder.display()),
                Err(e) => tracing::warn!("Veylvik's compiled programs not kept between runs: {e}"),
            }
        }
        Ok(renderer)
    }

    /// The one compositor of this process, on Klipp's shared GPU context:
    /// the viewer's and the export's, so a frame either made is kept for
    /// both. `None` without a GPU, or when Veylvik can't use it.
    pub fn shared() -> Option<Arc<Compositor>> {
        SHARED
            .get_or_init(|| {
                let ctx = klipp_effects::gpu_context::GpuContext::shared()?;
                match Compositor::new(ctx.device(), ctx.queue(), ctx.adapter_info()?.clone()) {
                    Ok(c) => {
                        if let Some(held) = PROJECT.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                            c.set_compositions(held);
                        }
                        c.set_media_states(MEDIA_STATES.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default());
                        c.set_assets(ASSETS.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default());
                        Some(Arc::new(c))
                    }
                    Err(why) => {
                        tracing::warn!("Veylvik compositions are shown as their media: Veylvik's renderer could not start on Klipp's device ({why})");
                        None
                    }
                }
            })
            .clone()
    }

    /// The renderer, for the Veylvik tab's editor to draw with: one budget
    /// and one set of caches for every composition in the process.
    /// After a GPU failure (out of memory, say) Veylvik's renderer refuses
    /// all work; this starts a new one in its place, so compositions show
    /// again once the GPU has room, without a restart of Klipp.
    pub fn renderer(&self) -> Arc<Renderer> {
        let mut held = self.renderer.lock().unwrap_or_else(|e| e.into_inner());
        if held.device_failed() {
            let mut at = self.renewed_at.lock().unwrap_or_else(|e| e.into_inner());
            if time_to_renew(*at, Instant::now()) {
                *at = Some(Instant::now());
                match Self::start(&self.device, &self.queue, &self.adapter) {
                    Ok(fresh) => {
                        *held = Arc::new(fresh);
                        self.renewals.fetch_add(1, Ordering::Release);
                        // Every clip source was made on the failed one, and
                        // a failure it gave is not a failure of the new one.
                        let mut state = self.state();
                        state.live.clear();
                        state.order.clear();
                        state.told.clear();
                        drop(state);
                        REVISION.fetch_add(1, Ordering::Release);
                        tracing::warn!("Veylvik's renderer failed on the GPU and was started again");
                    }
                    Err(why) => tracing::warn!("Veylvik's renderer failed on the GPU and could not start again yet: {why}"),
                }
            }
        }
        Arc::clone(&held)
    }

    /// How many times the renderer was started again after a GPU failure:
    /// an editor drawing with an older one makes a new one.
    pub fn renewals(&self) -> u64 {
        self.renewals.load(Ordering::Acquire)
    }

    /// Pictures asked of Veylvik so far, rendered or failed.
    pub fn renders(&self) -> u64 {
        self.renders.load(Ordering::Relaxed)
    }

    /// Pictures Veylvik gave so far: renders that showed a composition.
    pub fn composed(&self) -> u64 {
        self.composed.load(Ordering::Relaxed)
    }

    /// Whether a composition is being made ready now.
    pub fn preparing(&self) -> bool {
        self.state().live.values().any(|s| matches!(s, Slot::Preparing))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The compositions the project holds now. A composition whose bytes
    /// changed renders as it is now from the next frame.
    pub fn set_compositions(&self, compositions: Compositions) {
        let mut state = self.state();
        let changed: HashSet<CompositionId> = state
            .live
            .keys()
            .map(|k| k.composition)
            .chain(state.parsed.keys().copied())
            .filter(|id| match (state.compositions.get(id), compositions.get(id)) {
                (Some(a), Some(b)) => !Arc::ptr_eq(a, b) && a != b,
                _ => true,
            })
            .collect();
        state.parsed.retain(|id, _| !changed.contains(id));
        state.told.retain(|id| !changed.contains(id));
        state.compositions = compositions;
        // A composition edited (in the Veylvik tab, say) is taken by the
        // clip sources it has, in place: no frame of its clips shows the
        // media while it would be made again. One that is gone, or can't
        // be read or made now, is let go.
        let mut parsed: HashMap<CompositionId, Result<Composition, String>> = HashMap::new();
        for id in &changed {
            if state.compositions.contains_key(id) {
                parsed.insert(*id, Self::composition(&mut state, *id));
            }
        }
        let mut gone = Vec::new();
        for (key, slot) in state.live.iter_mut() {
            if !changed.contains(&key.composition) {
                continue;
            }
            let taken = match (slot, parsed.get(&key.composition)) {
                (Slot::Ready(live), Some(Ok(c))) => {
                    live.pool == crate::pool::pool_keys(c) && (key.clips.is_none() || live.clips == crate::clips::clip_keys(c)) && live.source.set_composition(c.clone()).is_ok()
                }
                _ => false,
            };
            if !taken {
                gone.push(*key);
            }
        }
        state.live.retain(|k, _| !gone.contains(k));
        state.order.retain(|k| !gone.contains(k));
        drop(state);
        // A render waiting on one that is gone asks again.
        self.prepared.notify_all();
    }

    /// The media under the clips changed (a file replaced or relinked, a
    /// proxy made, a source setting): no footage frame kept is used again.
    pub fn media_changed(&self) {
        let mut state = self.state();
        state.generation += 1;
        state.live.clear();
        state.order.clear();
        drop(state);
        self.prepared.notify_all();
    }

    /// What each media's frames are made from now, as one number per media
    /// (its file, proxy, decoding): a media whose number changed has its
    /// footage made again, and only that media. Asked on every sync of the
    /// media pool, most of which change nothing.
    pub fn set_media_states(&self, states: HashMap<MediaId, u64>) {
        let mut state = self.state();
        if state.media_states == states {
            return;
        }
        let stale = |k: &LiveKey| k.media.is_some_and(|m| states.get(&m).copied().unwrap_or(0) != k.media_state);
        state.live.retain(|k, _| !stale(k));
        state.order.retain(|k| !stale(k));
        state.media_states = states;
        drop(state);
        self.prepared.notify_all();
    }

    /// Each composition's assets folder now: in the project's folder, or
    /// none for a project never saved. A composition whose folder moved (a
    /// save somewhere else) is made again, reading its assets there.
    pub fn set_assets(&self, assets: HashMap<CompositionId, std::path::PathBuf>) {
        let mut state = self.state();
        if state.assets == assets {
            return;
        }
        let moved: HashSet<CompositionId> = state.live.keys().map(|k| k.composition).filter(|id| state.assets.get(id) != assets.get(id)).collect();
        state.live.retain(|k, _| !moved.contains(&k.composition));
        state.order.retain(|k| !moved.contains(&k.composition));
        state.assets = assets;
        drop(state);
        self.prepared.notify_all();
    }

    /// `inner` with every clip that names a composition shown through it,
    /// in `working`.
    pub fn source<'a>(self: &Arc<Self>, inner: &'a mut dyn FrameSource, working: WorkingColorspace) -> CompositionSource<'a> {
        CompositionSource { compositor: Arc::clone(self), inner, working, below: None }
    }

    /// The keys of the precomposition's clips composition `id` lays in.
    fn clip_keys(&self, id: CompositionId) -> std::collections::BTreeSet<String> {
        Self::composition(&mut self.state(), id).map(|c| crate::clips::clip_keys(&c)).unwrap_or_default()
    }

    /// The composition `id`, read from its bytes once.
    fn composition(state: &mut State, id: CompositionId) -> Result<Composition, String> {
        let bytes = state.compositions.get(&id).cloned().ok_or_else(|| "the project does not hold it".to_string())?;
        if let Some((held, parsed)) = state.parsed.get(&id) {
            if Arc::ptr_eq(held, &bytes) {
                return parsed.clone();
            }
        }
        // Upgraded to this Veylvik's node versions and validated.
        let parsed = crate::read_composition(&bytes);
        state.parsed.insert(id, (bytes, parsed.clone()));
        parsed
    }

    /// `clip`'s picture at `secs` in its media through composition `id`,
    /// `frame` being Klipp's own frame of it there, in `working`. A
    /// composition not ready yet is made ready on a thread of its own: for a
    /// `live` view this gives [`Declined::Preparing`] meanwhile; else it waits.
    fn render(self: &Arc<Self>, ask: Ask<'_>) -> Result<SourceFrame, Declined> {
        let Ask { clip, id, secs, fps, frame, size, working, live, frames, neighbours, below, scene } = ask;
        self.renders.fetch_add(1, Ordering::Relaxed);
        // A renderer that failed on the GPU is started again first.
        drop(self.renderer());
        let footage = self.on_gpu(frame)?;
        let reads_below = reads_below(id).then_some(size);
        // Nothing below (the clip is the lowest), or not at the render's
        // size: a clear picture stands in.
        let below = match below.filter(|b| reads_below == Some([b.width, b.height])) {
            Some(b) => Some(self.on_gpu(b)?),
            None => None,
        };
        let below_name = mix(BELOW_NAMES.fetch_add(1, Ordering::Relaxed));
        // The scene's clips at the render's size; one of another is left
        // out, and shows clear.
        let mut clips = HashMap::new();
        for (name, picture) in scene.unwrap_or_default().iter().filter(|(_, f)| [f.width, f.height] == size) {
            clips.insert(name.clone(), self.on_gpu(picture)?);
        }
        let given_clips = scene.is_some().then_some(size);
        let mut state = self.state();
        let deadline = Instant::now() + PREPARE_WAIT;
        let key = loop {
            // Asked again each time round: the media may have changed while
            // this waited.
            let media = clip.media_id();
            let media_state = media.and_then(|m| state.media_states.get(&m).copied()).unwrap_or(0);
            let key = LiveKey { composition: id, media, working, footage: [frame.width, frame.height], generation: state.generation, media_state, live, below: reads_below, clips: given_clips };
            match state.live.get(&key) {
                Some(Slot::Ready(_)) => break key,
                Some(Slot::Failed(why)) => return Err(Declined::Failed(why.clone())),
                Some(Slot::Preparing) => {}
                None => {
                    let composition = Self::composition(&mut state, id)?;
                    let assets = state.assets.get(&id).cloned();
                    state.live.insert(key, Slot::Preparing);
                    state.order.push(key);
                    while state.order.len() > LIVE_MAX {
                        let old = state.order.remove(0);
                        state.live.remove(&old);
                    }
                    if let Err(why) = self.prepare(composition, key, fps, frames, assets) {
                        state.live.insert(key, Slot::Failed(why.clone()));
                        return Err(Declined::Failed(why));
                    }
                }
            }
            if live {
                return Err(Declined::Preparing);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Declined::Failed(format!("not ready after {} s", PREPARE_WAIT.as_secs())));
            }
            state = self.prepared.wait_timeout(state, left).unwrap_or_else(|e| e.into_inner()).0;
        };
        let Some(Slot::Ready(live)) = state.live.get_mut(&key) else { unreachable!("ready, just seen") };
        let index = frame_index(secs, live.fps);
        let (own, _, _) = live.source.format().map_err(|e| e.to_string())?;
        let [w, h] = drawn_size(own, size);
        let mut out = match live.spare.take().and_then(|s| Arc::try_unwrap(s).ok()).filter(|c| (c.width, c.height) == (w, h)) {
            Some(mut reused) => {
                reused.linear = OnceLock::new();
                reused
            }
            None => Composed::new(&self.device, &self.queue, w, h),
        };
        out.scene = match &frame.pixels {
            SourcePixels::SceneReferred { transfer, .. } => Some(*transfer),
            SourcePixels::Gpu(g) => g.scene_transfer(),
            SourcePixels::Linear(_) => None,
        };
        // The frame's own start, exactly: a time rounded on the way (to
        // microseconds, say) can fall a hair before it, and Veylvik then
        // asks for the frame before, which Klipp hasn't given it.
        let at = frame_time(index, live.fps);
        let attempt = |live: &mut Live, readers: Option<Neighbours>| {
            *live.current.lock().unwrap_or_else(|e| e.into_inner()) = Some(Now { index, frame: Arc::clone(&footage), neighbours: readers, missed: false, below: below.clone(), below_name, clips: clips.clone() });
            let rendered = live.source.render(at, [w, h], &out.buffer, &working_pixels(working)).map_err(|e| e.to_string());
            // Klipp's frames are the footage of this render only.
            let now = live.current.lock().unwrap_or_else(|e| e.into_inner()).take();
            (rendered, now.is_some_and(|n| n.missed))
        };
        let mut readers = |reach| (reach != Reach::Frame).then(|| neighbours(reach));
        let (mut rendered, mut missed) = attempt(live, readers(live.reach));
        // It read another time and found none: from now on, and this frame
        // again, with Klipp's readers reaching further.
        while rendered.is_err() && missed {
            let Some(wider) = live.reach.wider() else { break };
            live.reach = wider;
            (rendered, missed) = attempt(live, readers(wider));
        }
        rendered?;
        let out = Arc::new(out);
        live.spare = Some(Arc::clone(&out));
        self.composed.fetch_add(1, Ordering::Relaxed);
        drawn(id);
        Ok(SourceFrame { pixels: SourcePixels::Gpu(out), width: w, height: h, pts: frame.pts })
    }

    /// Make `composition` ready for `key` on a thread of its own, its slot
    /// [`Slot::Preparing`] until then.
    fn prepare(self: &Arc<Self>, composition: Composition, key: LiveKey, fps: f64, frames: Option<u32>, assets: Option<std::path::PathBuf>) -> Result<(), String> {
        let compositor = Arc::clone(self);
        std::thread::Builder::new().name("klipp-veylvik-prepare".into()).spawn(move || {
            let started = Instant::now();
            // Made here, on this thread: a composition that films a scene
            // makes Veylvik's 3D renderer, its pipelines compiled then.
            let made = compositor.live(composition, key, fps, frames, assets).and_then(|live| {
                // Its kernels compiled now, so its first frame doesn't wait
                // on a driver compiling one; kept on disk for the next run.
                live.source.compile().map_err(|e| e.to_string())?;
                Ok(live)
            });
            tracing::info!("a clip's Veylvik composition {} prepared in {:.1} s{}", key.composition, started.elapsed().as_secs_f64(), made.as_ref().err().map(|e| format!(" and failed: {e}")).unwrap_or_default());
            let mut state = compositor.state();
            // Gone meanwhile (the media or the composition changed): what
            // was made is of the old one.
            if let Some(slot @ Slot::Preparing) = state.live.get_mut(&key) {
                *slot = match made {
                    Ok(live) => Slot::Ready(Box::new(live)),
                    Err(why) => Slot::Failed(why),
                };
            }
            drop(state);
            REVISION.fetch_add(1, Ordering::Release);
            compositor.prepared.notify_all();
        })
        .map(|_| ())
        .map_err(|e| format!("no thread to prepare it on ({e})"))
    }

    fn live(self: &Arc<Self>, composition: Composition, key: LiveKey, fps: f64, frames: Option<u32>, assets: Option<std::path::PathBuf>) -> Result<Live, String> {
        let current: Current = Arc::default();
        let held = Arc::clone(&current);
        // Weak: the compositor holds this through its clip sources.
        let compositor = Arc::downgrade(self);
        let [w, h] = key.footage;
        let fetch: crate::FrameFetch = Box::new(move |at| {
            let want = frame_index(at, fps);
            let mut held = held.lock().unwrap_or_else(|e| e.into_inner());
            let now = held.as_mut()?;
            if now.index == want {
                return Some(Arc::clone(&now.frame));
            }
            let compositor = compositor.upgrade()?;
            let found = now.neighbours.as_mut().and_then(|readers| {
                // A quarter into the frame, in clip time: inside it
                // whichever way a reader rounds.
                let t = (want as f64 + 0.25) / fps - readers.source_in;
                if let Some(frame) = readers.gpu.as_mut().and_then(|read| read(t)).and_then(|g| compositor.linear_on_device(g, w, h)) {
                    return Some(frame);
                }
                let (pixels, fw, fh) = readers.cpu.as_mut()?(t)?;
                ((fw, fh) == (w, h) && pixels.len() == w as usize * h as usize * 4).then(|| compositor.upload(pixels, w, h))
            });
            // None here: a render reaching further may find it.
            now.missed |= found.is_none();
            found
        });
        let rate = rate_of(fps);
        let duration = frames.map(|n| Time { ticks: i64::from(n) * i64::from(rate.rate), rate: rate.ticks as u32 });
        let info = SourceInfo { width: w, height: h, duration, frame_rate: Some(rate), frames, description: "the clip's media in Klipp".into() };
        let footage = ClipFootage::new(info, fps, [w, h], working_pixels(key.working), salt(&key), fetch);
        let host = Arc::new(KlippHost::new());
        host.insert(CLIP_MEDIA_KEY, Arc::new(HostSource::new(footage, FOOTAGE_BUDGET)));
        if let Some([bw, bh]) = key.below {
            let info = SourceInfo { width: bw, height: bh, duration, frame_rate: Some(rate), frames, description: "what is below the clip in Klipp".into() };
            let below = GivenFootage { info, size: [bw, bh], pixels: working_pixels(key.working), current: Arc::clone(&current), device: Arc::clone(&self.device), clear: OnceLock::new(), clip: None };
            host.insert(BELOW_KEY, Arc::new(HostSource::new(below, FOOTAGE_BUDGET)));
        }
        // The rest of what it names, by what each name is.
        let (mut clips, mut pool) = (std::collections::BTreeSet::new(), std::collections::BTreeSet::new());
        for (name, named) in crate::host_key::host_names(&composition) {
            match named {
                // Given above, whether it names them or not.
                HostKey::ClipMedia | HostKey::Below => {}
                // A precomposition's clip it lays in, the picture handed to
                // the render, clear where the clip isn't; a clip's own
                // composition has none to give.
                HostKey::Clip(_) => {
                    let Some([cw, ch]) = key.clips else { continue };
                    let info = SourceInfo { width: cw, height: ch, duration, frame_rate: Some(rate), frames, description: "a clip of the precomposition in Klipp".into() };
                    let footage = GivenFootage { info, size: [cw, ch], pixels: working_pixels(key.working), current: Arc::clone(&current), device: Arc::clone(&self.device), clear: OnceLock::new(), clip: Some(name.clone()) };
                    host.insert(name.as_str(), Arc::new(HostSource::new(footage, FOOTAGE_BUDGET)));
                    clips.insert(name);
                }
                // Media of Klipp's pool, decoded as an export decodes it;
                // one the pool hasn't (gone meanwhile) is unavailable.
                HostKey::Media(id) => {
                    if let Some(found) = project_media(id) {
                        let (item, state) = &*found;
                        // A live view plays from proxies as Klipp's viewer
                        // does; an export reads the files.
                        let proxies = key.live && USE_PROXIES.load(Ordering::Relaxed);
                        let footage = crate::editor_footage::EditorFootage::of(item, key.working, *state, proxies, Arc::clone(&self.device), Arc::clone(&self.queue));
                        host.insert(name.as_str(), Arc::new(HostSource::new(footage, FOOTAGE_BUDGET)));
                    }
                    pool.insert(name);
                }
            }
        }
        // Its assets in its folder in the project; a project never saved
        // has none yet, and an empty folder of the session's own stands in.
        let assets = assets.unwrap_or_else(no_assets);
        let source = ClipSource::new(self.renderer(), composition, assets, Some(host as Arc<dyn crate::Host>)).map_err(|e| e.to_string())?;
        Ok(Live { source, current, fps, reach: Reach::Frame, spare: None, pool, clips })
    }

    /// Klipp's frame as linear floats in the working space on the device:
    /// copied or expanded there when it is there, else sent up.
    fn on_gpu(&self, frame: &SourceFrame) -> Result<Arc<dyn GpuFramePixels>, String> {
        let (w, h) = (frame.width, frame.height);
        let pixels = u64::from(w) * u64::from(h);
        if let SourcePixels::Gpu(g) = &frame.pixels {
            match g.on_device() {
                Some((klipp_compose::OnDevice::Linear(buf), fw, fh)) if (fw, fh) == (w, h) && buf.size() >= pixels * 16 => {
                    let out = self.footage_buffer(pixels);
                    let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("veylvik footage copy") });
                    encoder.copy_buffer_to_buffer(buf, 0, &out, 0, pixels * 16);
                    self.queue.submit([encoder.finish()]);
                    return Ok(Arc::new(Footage::on_device(out, w, h, &self.device, &self.queue)));
                }
                Some((klipp_compose::OnDevice::Srgb8(buf), fw, fh)) if (fw, fh) == (w, h) && buf.size() >= pixels * 4 => {
                    let out = self.footage_buffer(pixels);
                    self.expand_srgb8(buf, &out, pixels);
                    return Ok(Arc::new(Footage::on_device(out, w, h, &self.device, &self.queue)));
                }
                _ => {}
            }
        }
        let linear = match &frame.pixels {
            SourcePixels::Linear(p) => Arc::clone(p),
            SourcePixels::Gpu(g) => g.read(),
            SourcePixels::SceneReferred { codes, transfer, source_to_working } => Arc::new(codes.to_scene_linear_rgba(*transfer, *source_to_working)),
        };
        if linear.len() as u64 != pixels * 4 {
            return Err(format!("Klipp's frame holds {} values for {w}×{h}", linear.len()));
        }
        Ok(self.upload(linear, w, h))
    }

    /// Linear floats from the CPU, sent up.
    fn upload(&self, linear: Arc<Vec<f32>>, w: u32, h: u32) -> Arc<dyn GpuFramePixels> {
        let buffer = crate::buffer_with(&self.device, &self.queue, "veylvik footage", bytemuck::cast_slice(&linear), wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
        let footage = Footage::on_device(buffer, w, h, &self.device, &self.queue);
        let _ = footage.linear.set(linear);
        Arc::new(footage)
    }

    /// A frame of Klipp's on the device as linear floats `w` × `h`: as it
    /// is, or a viewer stream's sRGB bytes expanded there. `None` for bytes
    /// at another size.
    fn linear_on_device(&self, frame: Arc<dyn GpuFramePixels>, w: u32, h: u32) -> Option<Arc<dyn GpuFramePixels>> {
        let pixels = u64::from(w) * u64::from(h);
        if !frame.srgb8() {
            return (frame.buffer().size() >= pixels * 16).then_some(frame);
        }
        if frame.source_size().is_some_and(|s| s != (w, h)) || frame.buffer().size() < pixels * 4 {
            return None;
        }
        let out = self.footage_buffer(pixels);
        self.expand_srgb8(frame.buffer(), &out, pixels);
        Some(Arc::new(Footage::on_device(out, w, h, &self.device, &self.queue)))
    }

    fn footage_buffer(&self, pixels: u64) -> wgpu::Buffer {
        self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("veylvik footage"),
            size: pixels * 16,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    /// `src`'s sRGB bytes into `dst` as linear floats, `pixels` of them.
    fn expand_srgb8(&self, src: &wgpu::Buffer, dst: &wgpu::Buffer, pixels: u64) {
        let bridge = self.bridge.get_or_init(|| Bridge::new(&self.device, &self.queue));
        const GROUP: u64 = 256;
        const MAX_X: u64 = 65_535;
        let groups = pixels.div_ceil(GROUP);
        let (x, y) = (groups.min(MAX_X), groups.div_ceil(MAX_X));
        let count = crate::buffer_with(&self.device, &self.queue, "veylvik footage srgb8 count", bytemuck::cast_slice(&[pixels as u32, (x * GROUP) as u32, 0, 0]), wgpu::BufferUsages::UNIFORM);
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("veylvik footage srgb8"),
            layout: &bridge.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: src.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: dst.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: bridge.lut.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: count.as_entire_binding() },
            ],
        });
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("veylvik footage srgb8") });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("veylvik footage srgb8"), timestamp_writes: None });
            pass.set_pipeline(&bridge.pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.dispatch_workgroups(x as u32, y as u32, 1);
        }
        self.queue.submit([encoder.finish()]);
    }

    fn tell_once(&self, id: CompositionId, why: &str) {
        FAILING.lock().unwrap_or_else(|e| e.into_inner()).insert(id, why.to_string());
        if self.state().told.insert(id) {
            tracing::warn!("a clip's Veylvik composition {id} is shown as its media: {why}");
        }
    }
}

/// Compositions that could not be drawn the last time they were asked,
/// and why: their clips show their media in their place. One drawn again
/// leaves.
static FAILING: Mutex<BTreeMap<CompositionId, String>> = Mutex::new(BTreeMap::new());

/// The compositions shown as their media because Veylvik could not draw
/// them, with why: the viewer and the export say so rather than show the
/// plain media as if it were the composition.
pub fn failing() -> Vec<(CompositionId, String)> {
    FAILING.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(k, v)| (*k, v.clone())).collect()
}

/// `id` was drawn: it is no longer failing.
fn drawn(id: CompositionId) {
    let mut f = FAILING.lock().unwrap_or_else(|e| e.into_inner());
    if !f.is_empty() {
        f.remove(&id);
    }
}

/// The open project's compositions, as the app last said: what every
/// render's clips are shown through once [`install`] has run.
static PROJECT: Mutex<Option<Compositions>> = Mutex::new(None);

/// The open project's compositions that read what is below their clip
/// ([`BELOW_KEY`]), as last set.
static READS_BELOW: Mutex<Option<HashSet<CompositionId>>> = Mutex::new(None);

/// Counts the pictures of what is below handed to renders: each is named
/// by its count, never the same name twice.
static BELOW_NAMES: AtomicU64 = AtomicU64::new(1);

/// Whether composition `id` of the open project reads what is below its
/// clip: a footage node of [`BELOW_KEY`] in it.
pub fn reads_below(id: CompositionId) -> bool {
    READS_BELOW.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|set| set.contains(&id))
}

/// Whether the composition in `bytes` has a footage node of [`BELOW_KEY`].
pub fn bytes_read_below(bytes: &[u8]) -> bool {
    // Read only when the word is there at all: most compositions never
    // name it, and this runs on every edit.
    if !bytes.windows(BELOW_KEY.len()).any(|w| w == BELOW_KEY.as_bytes()) {
        return false;
    }
    crate::read_composition(bytes).is_ok_and(|c| crate::host_key::host_keys(&c).contains(&crate::host_key::HostKey::Below))
}

/// The open project's compositions now: on open, on a save that gave a
/// copied clip its own, on a new project (none). Veylvik's renderer starts
/// with the first frame that needs it, never for a project without any.
pub fn set_project_compositions(compositions: Compositions) {
    let below: HashSet<CompositionId> = compositions.iter().filter(|(_, b)| bytes_read_below(b)).map(|(id, _)| *id).collect();
    *READS_BELOW.lock().unwrap_or_else(|e| e.into_inner()) = Some(below);
    let mut project = PROJECT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(Some(compositor)) = SHARED.get() {
        compositor.set_compositions(compositions.clone());
    }
    *project = (!compositions.is_empty()).then_some(compositions);
}

/// The open project's compositions, as the app last said.
pub fn project_compositions() -> Compositions {
    PROJECT.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// Composition `id`'s folder in the open project, as the app last said.
pub fn project_assets(id: CompositionId) -> Option<std::path::PathBuf> {
    ASSETS.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(&id).cloned()
}

/// Each composition's assets folder in the open project: see
/// [`Compositor::set_assets`]. Held for a compositor not started yet.
pub fn set_project_assets(assets: HashMap<CompositionId, std::path::PathBuf>) {
    let mut held = ASSETS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(Some(compositor)) = SHARED.get() {
        compositor.set_assets(assets.clone());
    }
    *held = Some(assets);
}

static ASSETS: Mutex<Option<HashMap<CompositionId, std::path::PathBuf>>> = Mutex::new(None);

/// The assets folder of a composition whose project has none yet: empty,
/// the session's own, so nothing is found that another put there.
fn no_assets() -> std::path::PathBuf {
    static DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("klipp-veylvik-no-assets-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    })
    .clone()
}

/// What each media's frames are made from now, one number per media: see
/// [`Compositor::set_media_states`]. Held for a compositor not started yet.
pub fn set_media_states(states: HashMap<MediaId, u64>) {
    let mut held = MEDIA_STATES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(Some(compositor)) = SHARED.get() {
        compositor.set_media_states(states.clone());
    }
    *held = Some(states);
}

/// The media states as the app last said, for the compositor when it starts.
static MEDIA_STATES: Mutex<Option<HashMap<MediaId, u64>>> = Mutex::new(None);

/// The open project's media pool, each item with what its frames are made
/// from: the media a composition lays in from the pool
/// ([`crate::pool::media_key`]).
pub fn set_project_media(media: HashMap<MediaId, (klipp_media::MediaItem, u64)>) {
    *POOL.lock().unwrap_or_else(|e| e.into_inner()) = Some(media.into_iter().map(|(id, m)| (id, Arc::new(m))).collect());
}

/// Media `id` of the open project's pool, as the app last said.
pub fn project_media(id: MediaId) -> Option<PoolMedia> {
    POOL.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(&id).cloned()
}

/// A pool item and what its frames are made from.
type PoolMedia = Arc<(klipp_media::MediaItem, u64)>;

static POOL: Mutex<Option<HashMap<MediaId, PoolMedia>>> = Mutex::new(None);

/// Whether Klipp's viewer plays from proxies: see [`set_use_proxies`].
static USE_PROXIES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Whether Klipp's viewer plays from proxies now: the pool's media a
/// composition lays in does too in a live view. A change makes them again.
pub fn set_use_proxies(on: bool) {
    if USE_PROXIES.swap(on, Ordering::Relaxed) != on {
        media_changed();
    }
}

/// Every media's frames may have changed (a decode setting of all of
/// them): Veylvik's footage frames are not used again.
pub fn media_changed() {
    if let Some(Some(compositor)) = SHARED.get() {
        compositor.media_changed();
    }
}

/// Show clips through their compositions in every Klipp render from now
/// on. Once, at start-up; `false` when something else was installed.
pub fn install() -> bool {
    klipp_compose::source_wrap::install(Arc::new(Wrap))
}

struct Wrap;

impl klipp_compose::source_wrap::SourceWrap for Wrap {
    fn active(&self) -> bool {
        // The lock let go before the renderer starts: starting reads it.
        let any = PROJECT.lock().unwrap_or_else(|e| e.into_inner()).is_some();
        any && Compositor::shared().is_some()
    }

    fn revision(&self) -> u64 {
        revision()
    }

    fn reads_below(&self, clip: &Clip) -> bool {
        clip.media_id().is_some() && clip.composition.is_some_and(reads_below)
    }

    fn wrap<'a>(&self, inner: &'a mut dyn FrameSource, working: WorkingColorspace) -> Box<dyn FrameSource + 'a> {
        match Compositor::shared() {
            Some(compositor) => Box::new(compositor.source(inner, working)),
            None => Box::new(Unwrapped(inner)),
        }
    }
}

/// A source read as it is: only if the renderer went away between
/// `active` and `wrap`, which it doesn't.
struct Unwrapped<'a>(&'a mut dyn FrameSource);

impl FrameSource for Unwrapped<'_> {
    fn frame(&mut self, clip: &Clip, source_secs: f64, width: u32, height: u32) -> Option<SourceFrame> {
        self.0.frame(clip, source_secs, width, height)
    }
}

/// What a live clip source's footage frames are of, as one number: the
/// session (Veylvik may keep pictures on disk, and nothing here is the same
/// in another session), the media, how Klipp delivers its frames, and the
/// media's generation.
fn salt(key: &LiveKey) -> u64 {
    static SESSION: OnceLock<u64> = OnceLock::new();
    let session = *SESSION.get_or_init(|| {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
        crate::mix(nanos ^ crate::mix(u64::from(std::process::id())))
    });
    let media = key.media.map(|m| m.0.as_u64_pair()).unwrap_or((0, 0));
    let working = key.working as u64;
    [media.0, media.1, working, u64::from(key.footage[0]) << 32 | u64::from(key.footage[1]), key.generation, key.media_state, u64::from(key.live), key.composition.0.as_u64_pair().0]
        .into_iter()
        .fold(session, |acc, part| crate::mix(acc ^ part))
}

pub(crate) fn frame_index(secs: f64, fps: f64) -> i64 {
    (secs * fps + 1e-6).floor() as i64
}

/// The start of frame `index` at `fps`, exact: the frame Veylvik's
/// footage reads at it is `index` again.
pub(crate) fn frame_time(index: i64, fps: f64) -> Time {
    let rate = rate_of(fps);
    Time { ticks: index * i64::from(rate.rate), rate: rate.ticks as u32 }
}

/// The size a composition of size `own` is drawn at for a frame Klipp
/// renders at `size`. One of the frame's shape (made at the sequence's
/// size) is the whole frame, drawn at the size asked: sharp at full size,
/// and no more work than it shows for a smaller preview. One of another
/// shape (made at its media's size, or before the sequence changed) is
/// drawn at its own size, and Klipp fits it into the frame as it fits
/// media.
pub(crate) fn drawn_size(own: [u32; 2], size: [u32; 2]) -> [u32; 2] {
    let (a, b) = (u64::from(own[0]) * u64::from(size[1]), u64::from(size[0]) * u64::from(own[1]));
    // The same shape, within a pixel's rounding at the smaller size.
    let close = a.abs_diff(b) <= u64::from(own[0].max(size[0])).max(u64::from(own[1].max(size[1])));
    if close && size[0] > 0 && size[1] > 0 { size } else { own }
}

/// `fps` as Veylvik's exact rate: whole rates as they are, NTSC's as
/// thousandths over 1001.
pub(crate) fn rate_of(fps: f64) -> Time {
    let ntsc = fps * 1001.0 / 1000.0;
    if (fps - fps.round()).abs() < 1e-6 {
        Time { ticks: fps.round() as i64, rate: 1 }
    } else if (ntsc - ntsc.round()).abs() < 1e-3 {
        Time { ticks: ntsc.round() as i64 * 1000, rate: 1001 }
    } else {
        Time { ticks: (fps * 1000.0).round() as i64, rate: 1000 }
    }
}

/// Klipp's frame handed to Veylvik as footage: linear floats on the device,
/// read back only if something on the CPU asks.
struct Footage {
    buffer: wgpu::Buffer,
    width: u32,
    height: u32,
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    linear: OnceLock<Arc<Vec<f32>>>,
}

impl Footage {
    fn on_device(buffer: wgpu::Buffer, width: u32, height: u32, device: &Arc<wgpu::Device>, queue: &Arc<wgpu::Queue>) -> Self {
        Self { buffer, width, height, device: Arc::clone(device), queue: Arc::clone(queue), linear: OnceLock::new() }
    }
}

impl GpuFramePixels for Footage {
    fn buffer(&self) -> &wgpu::Buffer {
        &self.buffer
    }
    fn read(&self) -> Arc<Vec<f32>> {
        Arc::clone(self.linear.get_or_init(|| Arc::new(read_back(&self.device, &self.queue, &self.buffer).unwrap_or_else(|| vec![0.0; self.width as usize * self.height as usize * 4]))))
    }
}

/// A composition's picture on the device, in Klipp's pixels: the clip's
/// source frame from here on.
struct Composed {
    buffer: wgpu::Buffer,
    width: u32,
    height: u32,
    /// The scene-referred source whose scene light the composition was
    /// given: the picture is that light still, and owes its display step.
    scene: Option<klipp_color::hdr::HdrTransfer>,
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    linear: OnceLock<Arc<Vec<f32>>>,
}

impl Composed {
    fn new(device: &Arc<wgpu::Device>, queue: &Arc<wgpu::Queue>, width: u32, height: u32) -> Self {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("veylvik picture"),
            size: u64::from(width) * u64::from(height) * 16,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self { buffer, width, height, scene: None, device: Arc::clone(device), queue: Arc::clone(queue), linear: OnceLock::new() }
    }
}

impl GpuPixels for Composed {
    fn scene_transfer(&self) -> Option<klipp_color::hdr::HdrTransfer> {
        self.scene
    }

    fn seed(&self, exec: &mut klipp_nodes::GraphExecutor, width: u32, height: u32) -> bool {
        if (self.width, self.height) == (width, height) {
            exec.prime_chain_from_gpu_linear_buffer(&self.buffer, width, height)
        } else {
            exec.prime_chain_fit_from_gpu_linear_buffer(&self.buffer, self.width, self.height, width, height)
        }
    }

    fn read(&self) -> Arc<Vec<f32>> {
        Arc::clone(self.linear.get_or_init(|| Arc::new(read_back(&self.device, &self.queue, &self.buffer).unwrap_or_else(|| vec![0.0; self.width as usize * self.height as usize * 4]))))
    }
}

/// `buffer` on the CPU, by polling as Klipp's own readbacks do on a device
/// the UI shares.
fn read_back(device: &wgpu::Device, queue: &wgpu::Queue, buffer: &wgpu::Buffer) -> Option<Vec<f32>> {
    let size = buffer.size();
    let staging = device.create_buffer(&wgpu::BufferDescriptor { label: Some("veylvik picture read back"), size, usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("veylvik picture read back") });
    encoder.copy_buffer_to_buffer(buffer, 0, &staging, 0, size);
    queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    staging.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    match klipp_effects::gpu::poll_until_mapped(device, &rx) {
        Ok(Ok(())) => {
            let out = bytemuck::cast_slice::<u8, f32>(&staging.slice(..).get_mapped_range()).to_vec();
            staging.unmap();
            Some(out)
        }
        other => {
            tracing::warn!("a Veylvik picture could not be read back ({other:?})");
            None
        }
    }
}

/// A picture Klipp hands each render, as footage: what is below a clip in
/// the frame Klipp renders ([`BELOW_KEY`]), or a precomposition's clip
/// (its key), and a clear one when there is none (the clip is the lowest,
/// or not in play). Named anew each render.
struct GivenFootage {
    info: SourceInfo,
    size: [u32; 2],
    pixels: crate::HostPixels,
    current: Current,
    device: Arc<wgpu::Device>,
    /// The clear picture, made the first time there is none.
    clear: OnceLock<wgpu::Buffer>,
    /// The precomposition's clip, by key; `None` for what is below.
    clip: Option<String>,
}

impl crate::HostMedia for GivenFootage {
    fn info(&self) -> SourceInfo {
        self.info.clone()
    }

    fn identity(&self, _time: Time) -> u64 {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |n| n.below_name)
    }

    fn frame(&self, _time: Time, _target: Option<[u32; 2]>) -> veylvik_render::Result<crate::HostFrame> {
        let given = self.current.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|n| {
            match &self.clip {
                None => n.below.as_ref(),
                Some(key) => n.clips.get(key),
            }
            .map(|b| b.buffer().clone())
        });
        let buffer = given.unwrap_or_else(|| {
            let [w, h] = self.size;
            // A new buffer is zeroed: clear, transparent.
            self.clear
                .get_or_init(|| self.device.create_buffer(&wgpu::BufferDescriptor { label: Some("veylvik nothing given"), size: u64::from(w) * u64::from(h) * 16, usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC, mapped_at_creation: false }))
                .clone()
        });
        Ok(crate::HostFrame { buffer, width: self.size[0], height: self.size[1], pixels: self.pixels })
    }
}

/// A frame source whose clips with a composition are shown through it.
pub struct CompositionSource<'a> {
    compositor: Arc<Compositor>,
    inner: &'a mut dyn FrameSource,
    working: WorkingColorspace,
    /// What is below the clip whose frame is asked next, from the renderer.
    below: Option<(klipp_core::ClipId, SourceFrame)>,
}

impl CompositionSource<'_> {
    fn composed(clip: &Clip) -> Option<CompositionId> {
        clip.composition.filter(|_| clip.media_id().is_some())
    }
}

impl FrameSource for CompositionSource<'_> {
    fn below(&mut self, clip: &Clip, below: Option<SourceFrame>) {
        self.below = below.map(|b| (clip.id, b));
    }

    fn scene(&mut self, clip: &Clip, scene_secs: f64, scene: SourceFrame) -> SourceFrame {
        let (Some(id), Some(inside)) = (clip.composition, clip.precomp.clone()) else { return scene };
        let fps = inside.fps.as_f64().max(1.0);
        let frames = Some(((inside.total_duration().to_secs_f64() * fps).round() as u32).max(1));
        let (width, height) = (scene.width, scene.height);
        // Each of the scene's clips the composition lays in, in play now:
        // its footage where the clip is in its media, through its trim and
        // speed, at the render's size. The scene keeps its clips' ids; this
        // instance of it renames them.
        let mut given = Vec::new();
        for name in self.compositor.clip_keys(id) {
            let Some(kept) = crate::clips::clip_of_key(&name) else { continue };
            let renamed = klipp_timeline::flatten::instance_id(clip.id, kept);
            let Some(inner) = inside.all_clips().find(|c| c.id == renamed || c.id == kept) else { continue };
            let Some(secs) = crate::clips::media_secs(inner, scene_secs, fps) else { continue };
            let Some(f) = self.inner.frame(inner, secs, width, height) else { continue };
            let f = match f {
                f @ SourceFrame { pixels: SourcePixels::Gpu(_) | SourcePixels::Linear(_), .. } if (f.width, f.height) == (width, height) => f,
                f => SourceFrame { pixels: SourcePixels::Linear(klipp_compose::render::source_linear(f, width, height)), width, height, pts: None },
            };
            given.push((name, f));
        }
        let live = self.inner.shows_live();
        let mut neighbours = |_| Neighbours { gpu: None, cpu: None, source_in: 0.0 };
        let ask = Ask { clip, id, secs: scene_secs, fps, frame: &scene, size: [width, height], working: self.working, live, frames, neighbours: &mut neighbours, below: None, scene: Some(&given) };
        match self.compositor.render(ask) {
            Ok(picture) => picture,
            Err(Declined::Preparing) => scene,
            Err(Declined::Failed(why)) => {
                self.compositor.tell_once(id, &why);
                scene
            }
        }
    }

    fn frame(&mut self, clip: &Clip, source_secs: f64, width: u32, height: u32) -> Option<SourceFrame> {
        let frame = self.inner.frame(clip, source_secs, width, height)?;
        let Some(id) = Self::composed(clip) else { return Some(frame) };
        let below = self.below.as_ref().filter(|(c, _)| *c == clip.id).map(|(_, b)| b);
        let fps = self.inner.media_fps(clip).filter(|f| *f > 0.0).unwrap_or(25.0);
        let live = self.inner.shows_live();
        let frames = self.inner.media_range(clip).map(|(start, end)| ((end - start).max(0.0) * fps + 1e-6).floor() as u32);
        let (working, [w, h]) = (self.working, [frame.width, frame.height]);
        let inner = &mut *self.inner;
        let mut neighbours = |reach| Neighbours {
            gpu: inner.temporal_frames_on_gpu(clip, working, w, h),
            cpu: if reach == Reach::Files { inner.temporal_frames_linear_at_size(clip, working, w, h) } else { None },
            source_in: clip.source_in.to_secs_f64(),
        };
        let ask = Ask { clip, id, secs: source_secs, fps, frame: &frame, size: [width, height], working, live, frames, neighbours: &mut neighbours, below, scene: None };
        match self.compositor.render(ask) {
            Ok(picture) => Some(picture),
            Err(Declined::Preparing) => Some(frame),
            Err(Declined::Failed(why)) => {
                self.compositor.tell_once(id, &why);
                Some(frame)
            }
        }
    }

    // A composed clip's other frames would be its media's, not its
    // composition's: until they are composed too, it has none, and what
    // reads them reads the current frame alone.
    fn frame_after_on_gpu(&mut self, clip: &Clip, source_secs: f64, working: WorkingColorspace, width: u32, height: u32) -> Option<(f64, Arc<dyn GpuFramePixels>)> {
        if Self::composed(clip).is_some() {
            return None;
        }
        self.inner.frame_after_on_gpu(clip, source_secs, working, width, height)
    }

    fn frame_after(&mut self, clip: &Clip, source_secs: f64, width: u32, height: u32) -> Option<SourceFrame> {
        if Self::composed(clip).is_some() {
            return None;
        }
        self.inner.frame_after(clip, source_secs, width, height)
    }

    // Its picture is not its file's: never held as a still or a parked file.
    fn still_file(&mut self, clip: &Clip) -> Option<klipp_compose::HeldFile> {
        if Self::composed(clip).is_some() {
            return None;
        }
        self.inner.still_file(clip)
    }

    fn held_file(&mut self, clip: &Clip) -> Option<klipp_compose::HeldFile> {
        if Self::composed(clip).is_some() {
            return None;
        }
        self.inner.held_file(clip)
    }

    fn temporal_frames(&mut self, clip: &Clip) -> Option<klipp_plugin::FrameProviderFn> {
        if Self::composed(clip).is_some() {
            return None;
        }
        self.inner.temporal_frames(clip)
    }

    fn temporal_frames_linear(&mut self, clip: &Clip, working: WorkingColorspace) -> Option<klipp_compose::LinearFrameProviderFn> {
        if Self::composed(clip).is_some() {
            return None;
        }
        self.inner.temporal_frames_linear(clip, working)
    }

    fn temporal_frames_linear_at_size(&mut self, clip: &Clip, working: WorkingColorspace, width: u32, height: u32) -> Option<klipp_compose::LinearFrameProviderFn> {
        if Self::composed(clip).is_some() {
            return None;
        }
        self.inner.temporal_frames_linear_at_size(clip, working, width, height)
    }

    fn temporal_frames_on_gpu(&mut self, clip: &Clip, working: WorkingColorspace, width: u32, height: u32) -> Option<klipp_compose::GpuFrameProviderFn> {
        if Self::composed(clip).is_some() {
            return None;
        }
        self.inner.temporal_frames_on_gpu(clip, working, width, height)
    }

    fn shows_live(&mut self) -> bool {
        self.inner.shows_live()
    }

    // The media's own facts and other media stay the source's.
    fn media_range(&mut self, clip: &Clip) -> Option<(f64, f64)> {
        self.inner.media_range(clip)
    }

    fn media_fps(&mut self, clip: &Clip) -> Option<f64> {
        self.inner.media_fps(clip)
    }

    // Analysis (faces, scopes' stored results) is of the media; a composed
    // clip's picture is another, so none is used for it.
    fn analysis_key(&mut self, clip: &Clip, kind: klipp_analysis::assets::AssetKind) -> Option<klipp_analysis::assets::AssetKey> {
        if Self::composed(clip).is_some() {
            return None;
        }
        self.inner.analysis_key(clip, kind)
    }

    fn subject_matte_dir(&mut self, clip: &Clip, model: u32) -> Option<std::path::PathBuf> {
        if Self::composed(clip).is_some() {
            return None;
        }
        self.inner.subject_matte_dir(clip, model)
    }

    fn media_frame(&mut self, media: &str, secs: f64, working: WorkingColorspace, width: u32, height: u32) -> Result<Vec<f32>, klipp_nodes::side_picture::SideMissing> {
        self.inner.media_frame(media, secs, working, width, height)
    }

    fn media_transfer(&mut self, media: &str) -> Option<klipp_color::hdr::HdrTransfer> {
        self.inner.media_transfer(media)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_renderer_is_started_again_at_once_then_not_every_frame() {
        let now = Instant::now();
        assert!(time_to_renew(None, now), "the first failure: at once");
        assert!(!time_to_renew(Some(now), now + Duration::from_millis(16)), "not the next frame");
        assert!(!time_to_renew(Some(now), now + RENEW_EVERY - Duration::from_millis(1)));
        assert!(time_to_renew(Some(now), now + RENEW_EVERY), "again after the wait");
    }

    #[test]
    fn a_failing_composition_is_listed_until_it_is_drawn_again() {
        let id = CompositionId::new();
        FAILING.lock().unwrap().insert(id, "Out of Memory".into());
        assert!(failing().iter().any(|(f, why)| *f == id && why == "Out of Memory"));
        drawn(id);
        assert!(!failing().iter().any(|(f, _)| *f == id), "drawn again: not failing");
    }

    fn parts(t: Time) -> (i64, u32) {
        (t.ticks, t.rate)
    }

    /// The footage bridge's shader parses and validates without a GPU: an
    /// error in it would otherwise show only on a machine with one, as a
    /// pipeline left out.
    #[test]
    fn the_bridge_shader_compiles() {
        if let Err(e) = klipp_effects::shader_check::validate(include_str!("shaders/srgb8_to_linear.wgsl")) {
            panic!("srgb8_to_linear: {e}");
        }
    }

    #[test]
    fn rates_are_exact() {
        assert_eq!(parts(rate_of(25.0)), (25, 1));
        assert_eq!(parts(rate_of(30000.0 / 1001.0)), (30000, 1001));
        assert_eq!(parts(rate_of(24000.0 / 1001.0)), (24000, 1001));
        assert_eq!(parts(rate_of(12.5)), (12500, 1000));
    }

    /// A frame's time names that frame again where Veylvik's footage reads
    /// it, at every rate and far into a clip. In microseconds, every third
    /// A composition of the frame's shape is drawn at the size Klipp
    /// renders at, a preview's too; one of another shape at its own size.
    #[test]
    fn a_composition_of_the_frames_shape_is_drawn_at_the_frames_size() {
        assert_eq!(drawn_size([3840, 2160], [1920, 1080]), [1920, 1080], "a half-size preview");
        assert_eq!(drawn_size([1920, 1080], [3840, 2160]), [3840, 2160], "a sequence at twice the size");
        assert_eq!(drawn_size([1920, 1080], [961, 540]), [961, 540], "a preview rounded a pixel");
        assert_eq!(drawn_size([1080, 1920], [1920, 1080]), [1080, 1920], "a portrait composition in a landscape frame");
        assert_eq!(drawn_size([1920, 1080], [0, 0]), [1920, 1080]);
    }

    /// frame at 23.976 named the frame before.
    #[test]
    fn a_frames_time_names_that_frame() {
        for fps in [24000.0 / 1001.0, 30000.0 / 1001.0, 60000.0 / 1001.0, 25.0, 24.0, 12.5] {
            for index in (0..20_000).chain([1_000_000, 10_000_000]) {
                let secs = frame_time(index, fps).seconds().unwrap();
                assert_eq!(frame_index(secs, fps), index, "{fps} fps, frame {index}");
            }
        }
        let rounded = crate::time_from_secs(1.0 / (24000.0 / 1001.0)).seconds().unwrap();
        assert_eq!(frame_index(rounded, 24000.0 / 1001.0), 0, "what microseconds did");
    }

    /// The wrapper answers every question the trait asks: a method the
    /// trait gains and the wrapper doesn't forward would answer with the
    /// default, and a feature would stop working for every clip.
    #[test]
    fn every_frame_source_method_is_answered() {
        let trait_src = include_str!("../../klipp-compose/src/render.rs");
        let start = trait_src.find("pub trait FrameSource {").expect("the trait");
        let end = start + trait_src[start..].find("\n}\n").expect("its end");
        let names = |text: &str| -> Vec<String> {
            text.lines().filter_map(|l| l.trim_start().strip_prefix("fn ")).map(|l| l.split(['(', '<']).next().unwrap_or("").to_string()).collect()
        };
        let own = include_str!("compose.rs");
        let at = own.find("impl FrameSource for CompositionSource").expect("the impl");
        let impl_end = at + own[at..].find("\n}\n").expect("its end");
        let mut wanted = names(&trait_src[start..end]);
        let mut have = names(&own[at..impl_end]);
        wanted.sort();
        have.sort();
        assert_eq!(wanted, have);
    }
}
