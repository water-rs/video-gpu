use async_channel::{Receiver as AsyncReceiver, Sender as AsyncSender};
use core::cell::{Cell, RefCell};
use core::fmt;
use futures::FutureExt as _;
use std::{
    collections::VecDeque,
    fs,
    num::{NonZeroU64, NonZeroUsize},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use crate::SPHERICAL_VIDEO_SHADER;
use executor_core::spawn_local;
use nami::{Computed, Signal, collection::SignalCollection, watcher::BoxWatcherGuard};
use num_traits::ToPrimitive;
use uuid::Uuid;
use waterkit_audio::{
    AudioOutput, MediaCommand, MediaMetadata, MediaSession, PlaybackState, QueueNavigationControls,
    StreamingAudioPlayer,
};
use waterkit_codec::{DecodedFrameUploader, GpuFrame as DecodedGpuFrame, LinearRgbaConverter};
use waterkit_fs::WaterFs;
#[cfg(target_os = "android")]
use waterkit_video::AndroidOffloadAudioController;
use waterkit_video::streaming::{
    AssetCache, BandwidthEstimator, DownloadEvent, ProgressiveDownloadRequest, Url as StreamingUrl,
    download,
};
use waterkit_video::{
    ColorPrimaries, ColorRange, DecodedVideoFrame as EngineDecodedVideoFrame,
    EmbeddedSubtitleTrack as EmbeddedSubtitleSourceTrack,
    LivePlaybackRateRange as EngineLivePlaybackRateRange, LiveWindow as EngineLiveWindow,
    MatrixCoefficients, PictureInPictureCommand, PictureInPictureCommandStream,
    PictureInPictureController, PictureInPictureControllerState, PictureInPictureHostId,
    SelectableAudioTrack, SelectableSubtitleTrack, SelectableVideoTrack, SubtitleCue,
    SubtitleTrackSelection as EngineSubtitleTrackSelection, TimedMetadata as EngineTimedMetadata,
    TransferFunction, VideoColorInfo, VideoReader, active_subtitle_text, embedded_subtitle_tracks,
    parse_subtitles_from_path, read_embedded_subtitle_cues,
};
use waterui_accessibility::{AccessibilityLabel, AccessibilityRole};
use waterui_animation::Angle;
use waterui_capture::ContentLedger;
use waterui_capture::content_ledger::OwedContent;
use waterui_controls::{button, slider::slider};
use waterui_core::{
    AnyView, Binding, Environment, Metadata, Retain, SignalExt as _, State, View, binding,
    env::With,
    id::SelfId,
    layout::{ProposalSize, Size, ViewDimensions},
};
use waterui_graphics::gpu::interop::{
    ChromaSiting, ExternalFrame, FrameColor, Primaries, RgbAlpha, Transfer, YuvMatrix, YuvRange,
};
use waterui_graphics::gpu::wgpu;
use waterui_graphics::{
    Color, Context as GpuContentContext, ExternalFrameSource, ExternalFrameView,
    Frame as GpuContentFrame, FrameOutput, GpuContent, GpuView, RedrawHandle,
};
use waterui_interaction::gesture::{
    DragGesture, GestureEvent, GestureObserver, GesturePhase, MagnificationGesture,
};
use waterui_layout::{
    ContentMode,
    frame::Frame,
    overlay,
    stack::{Alignment, HStack, hstack, vstack},
};
use waterui_text::Text;

use waterui_video::video::{BoundVideoEventHandler, NativeVideoConfig, NativeVideoPlayerConfig};
use waterui_video::{
    AudioTrackInfo, AudioTrackSelection, DEFAULT_ASPECT, Delivery, DrmConfiguration,
    EquirectangularProjection, LiveWindow, MediaItem, PlaybackConfiguration, PlaybackMetrics,
    PlaybackOutputPath, PlaybackPhase, PlaybackPolicy, PlaybackPowerPolicy, PlayerController,
    RepeatMode, SphericalStereoLayout, SphericalViewport, SubtitleSelection, SubtitleTrack,
    SubtitleTrackInfo, SubtitleTrackOrigin, TimedMetadata, TrackCatalog, Url, VideoEvent,
    VideoProjection, VideoTrackInfo, VideoTrackSelection, Volume, fit_video,
};

use crate::VideoGpuOptions;
#[cfg(target_os = "android")]
use crate::android_video_surface::{
    AndroidVideoSurfaceBridge, AndroidVideoSurfaceHost, AndroidVideoSurfaceReceiver,
    video_surface_channel,
};
#[cfg(target_os = "android")]
use crate::decoder_worker::{
    AndroidAudioProcessing, AndroidAudioRoute, AndroidPlaybackClock, AndroidPlaybackConfig,
    AndroidPowerCompatibility, AndroidVideoAccess,
};
use crate::decoder_worker::{
    DecoderOutput, DecoderWorker, ProgressiveDecoderConfig, SegmentedDecoderConfig,
    SegmentedProtocol,
};
use crate::latest_channel::{LatestSender, latest_channel};

const SEEK_POSITION_EPSILON: Duration = Duration::from_millis(5);
const SEEK_RESTART_THROTTLE: Duration = Duration::from_millis(40);
#[cfg(target_os = "android")]
const PICTURE_IN_PICTURE_STATUS_POLL_INTERVAL: Duration = Duration::from_millis(250);
const PRESENT_TOLERANCE: Duration = Duration::from_millis(3);
const VOD_FRAME_DROP_THRESHOLD: Duration = Duration::from_millis(300);
const STREAMING_PROBE_INTERVAL_BYTES: usize = 256 * 1024;
const STREAMING_MIN_READY_BYTES: usize = 512 * 1024;
const DOWNLOAD_PROGRESS_REPORT_INTERVAL_BYTES: usize = 64 * 1024;
const MIN_PLAYBACK_RATE: f32 = 0.25;
const MAX_PLAYBACK_RATE: f32 = 4.0;
const NORMAL_PLAYBACK_RATE: f32 = 1.0;
const AUDIO_FOCUS_DUCK_FACTOR: f32 = 0.2;
const METRICS_REPORT_INTERVAL: Duration = Duration::from_millis(500);
const BUFFER_LEVEL_REPORT_STEP_MS: u32 = 50;
const SPHERICAL_GESTURE_DEGREES_PER_POINT: f32 = 0.2;
/// Pump cadence while a decode worker or source download is active.
const PUMP_ACTIVE_INTERVAL_MS: u64 = 16;
/// Pump cadence when nothing is pending: playback bookkeeping stays
/// responsive without burning the UI thread.
const PUMP_IDLE_INTERVAL_MS: u64 = 120;
/// Upper bound for the wait before a due video frame is presented.
const PUMP_PENDING_FRAME_CAP_MS: u64 = 50;
type OnEvent = Option<Rc<dyn Fn(VideoEvent) + 'static>>;

/// Shares the event handler the backend bound to the rendering environment.
///
/// The runtime player and its many sub-tasks share the callback via `Rc`
/// clones, which requires the inner closure to be `Fn(VideoEvent)`.
fn shared_event_handler(handler: BoundVideoEventHandler) -> Rc<dyn Fn(VideoEvent)> {
    Rc::new(move |event| handler.call(event))
}

fn emit_event(handler: &OnEvent, event: VideoEvent) {
    if let Some(handler) = handler {
        handler(event);
    }
}

fn u32_to_f32(value: u32, name: &str) -> f32 {
    value
        .to_f32()
        .unwrap_or_else(|| panic!("{name} must fit into f32"))
}

/// The width a video answers to an unspecified width proposal before its
/// source reports its size.
const FALLBACK_WIDTH: f32 = 320.0;

/// The height a video answers to an unspecified height proposal before its
/// source reports its size.
const FALLBACK_HEIGHT: f32 = FALLBACK_WIDTH / DEFAULT_ASPECT;

/// A picture that fills the proposal on both axes, 320 × 180 on an
/// unspecified axis: how `Fill` and `Stretch` answer, and how a `Fit` picture
/// fills the size its [`fit_video`] layout gives it.
fn fill_proposal(proposal: ProposalSize) -> ViewDimensions {
    ViewDimensions::new(Size::new(
        proposal.width.unwrap_or(FALLBACK_WIDTH),
        proposal.height.unwrap_or(FALLBACK_HEIGHT),
    ))
}

/// The source's size as the layout reads it: the aspect ratio a `Fit` video
/// answers by, and its natural width — the source's pixel width taken as
/// points.
#[derive(Clone)]
struct VideoSizeBindings {
    aspect: Binding<f32>,
    natural_width: Binding<Option<f32>>,
    reported: Rc<Cell<Option<(u32, u32)>>>,
}

impl VideoSizeBindings {
    fn new() -> Self {
        Self {
            aspect: binding(DEFAULT_ASPECT),
            natural_width: binding(None),
            reported: Rc::new(Cell::new(None)),
        }
    }

    /// Publishes the source's pixel dimensions, `None` until it reports them.
    fn report(&self, dimensions: Option<(u32, u32)>) {
        if self.reported.replace(dimensions) == dimensions {
            return;
        }
        let (aspect, natural_width) =
            dimensions.map_or((DEFAULT_ASPECT, None), |(width, height)| {
                let width = u32_to_f32(width, "video width");
                (width / u32_to_f32(height, "video height"), Some(width))
            });
        self.aspect.set(aspect);
        self.natural_width.set(natural_width);
    }

    /// `picture` laid out as a `Fit` video sized by these bindings.
    fn fit(&self, picture: impl View) -> AnyView {
        AnyView::new(fit_video(
            picture,
            self.aspect.clone().into(),
            self.natural_width.clone().into(),
        ))
    }
}

fn usize_to_f64(value: usize, name: &str) -> f64 {
    value
        .to_f64()
        .unwrap_or_else(|| panic!("{name} must fit into f64"))
}

fn u64_to_usize(value: u64, name: &str) -> usize {
    usize::try_from(value).unwrap_or_else(|_| panic!("{name} must fit into usize"))
}

fn f64_to_f32(value: f64, name: &str) -> f32 {
    value
        .to_f32()
        .unwrap_or_else(|| panic!("{name} must fit into f32"))
}

fn f64_to_u64(value: f64, name: &str) -> u64 {
    value
        .to_u64()
        .unwrap_or_else(|| panic!("{name} must fit into u64"))
}

fn downloaded_len(path: &Path) -> usize {
    fs::metadata(path)
        .ok()
        .map_or(0, |meta| u64_to_usize(meta.len(), "downloaded file length"))
}

fn playback_clock_position(
    audio_position: Option<Duration>,
    anchor_pts: Duration,
    anchor_elapsed: Option<Duration>,
    playback_rate: f32,
) -> Duration {
    if let Some(position) = audio_position.filter(|position| *position > Duration::ZERO) {
        return position;
    }

    anchor_elapsed.map_or(anchor_pts, |elapsed| {
        anchor_pts.saturating_add(elapsed.mul_f64(f64::from(playback_rate)))
    })
}

const fn clamp_playback_rate(rate: f32) -> f32 {
    if rate.is_finite() {
        rate.clamp(MIN_PLAYBACK_RATE, MAX_PLAYBACK_RATE)
    } else {
        1.0
    }
}

fn select_live_catch_up_rate(
    current_rate: f32,
    position: Duration,
    target: Duration,
    tolerance: Duration,
    minimum_rate: f32,
    maximum_rate: f32,
) -> f32 {
    let behind = target.saturating_sub(position);
    let ahead = position.saturating_sub(target);
    let release_tolerance = tolerance / 2;
    if current_rate > NORMAL_PLAYBACK_RATE {
        if behind > release_tolerance {
            maximum_rate
        } else {
            NORMAL_PLAYBACK_RATE
        }
    } else if current_rate < NORMAL_PLAYBACK_RATE {
        if ahead > release_tolerance {
            minimum_rate
        } else {
            NORMAL_PLAYBACK_RATE
        }
    } else if behind > tolerance {
        maximum_rate
    } else if ahead > tolerance {
        minimum_rate
    } else {
        NORMAL_PLAYBACK_RATE
    }
}

fn effective_audio_volume(requested: Volume, muted: bool, audio_focus_ducked: bool) -> f32 {
    let base_volume = if muted { 0.0 } else { requested.level() };
    if audio_focus_ducked {
        base_volume * AUDIO_FOCUS_DUCK_FACTOR
    } else {
        base_volume
    }
}

const fn should_wait_for_vod_buffering(
    policy: PlaybackPolicy,
    source_downloading: bool,
    has_download_total: bool,
    first_frame_presented: bool,
    buffered_ahead_ms: u32,
) -> bool {
    if policy.realtime() || !source_downloading || !has_download_total {
        return false;
    }

    let threshold_ms = if first_frame_presented {
        policy.vod_resume_buffer_ms()
    } else {
        policy.vod_start_buffer_ms()
    };
    buffered_ahead_ms < threshold_ms
}

const fn should_enter_vod_stall_buffering(
    policy: PlaybackPolicy,
    source_downloading: bool,
    has_download_total: bool,
    first_frame_presented: bool,
    buffered_ahead_ms: u32,
) -> bool {
    if policy.realtime() || !source_downloading || !has_download_total || !first_frame_presented {
        return false;
    }

    buffered_ahead_ms <= policy.vod_stall_buffer_ms()
}

#[derive(Clone)]
struct PlayerBindings {
    is_playing: Binding<bool>,
    progress_display: Binding<f64>,
    seek_target_seconds: Binding<f64>,
    seek_generation: Binding<u64>,
    picture_in_picture_request: Binding<u64>,
    duration_seconds: Binding<f64>,
    position_seconds: Binding<f64>,
    live_window: Binding<Option<LiveWindow>>,
    is_buffering: Binding<bool>,
    playback_rate: Binding<f32>,
    preserve_pitch: Binding<bool>,
    audio_track_labels: Binding<Vec<String>>,
    video_track_labels: Binding<Vec<String>>,
}

#[derive(Clone)]
struct PlaybackUiBindings {
    desired_playing: Binding<bool>,
    seek_target_seconds: Binding<f64>,
    seek_generation: Binding<u64>,
    step_forward_generation: Binding<u64>,
    step_backward_generation: Binding<u64>,
    duration_seconds: Binding<f64>,
    position_seconds: Binding<f64>,
    live_window: Binding<Option<LiveWindow>>,
    phase: Binding<PlaybackPhase>,
    repeat: Binding<RepeatMode>,
}

#[derive(Clone)]
struct PlayerControlBindings {
    controller: PlayerController,
    audio_track_labels: Binding<Vec<String>>,
    audio_track_selection: Binding<AudioTrackSelection>,
    video_track_labels: Binding<Vec<String>>,
    video_track_selection: Binding<VideoTrackSelection>,
    subtitle_track_labels: Binding<Vec<String>>,
    subtitle_selection: Binding<SubtitleSelection>,
    has_previous: Binding<bool>,
    has_next: Binding<bool>,
    is_playing: Binding<bool>,
    progress: Binding<f64>,
    picture_in_picture_request: Binding<u64>,
    duration_seconds: Binding<f64>,
    position_seconds: Binding<f64>,
    is_buffering: Binding<bool>,
    playback_rate: Binding<f32>,
    preserve_pitch: Binding<bool>,
    volume: Binding<Volume>,
    muted: Binding<bool>,
}

struct TransportBindings {
    controller: PlayerController,
    has_previous: Binding<bool>,
    has_next: Binding<bool>,
    is_playing: Binding<bool>,
    progress: Binding<f64>,
    picture_in_picture_request: Binding<u64>,
    duration_seconds: Binding<f64>,
    muted: Binding<bool>,
    volume_level: Binding<f64>,
    audio_toggle: AnyView,
    video_toggle: AnyView,
    subtitle_toggle: AnyView,
    speed_controls: AnyView,
}

impl PlayerBindings {
    fn progress_control_binding(&self) -> Binding<f64> {
        let seek_target_seconds = self.seek_target_seconds.clone();
        let seek_generation = self.seek_generation.clone();
        let duration_seconds = self.duration_seconds.clone();
        let live_window = self.live_window.clone();
        Binding::mapping(
            &self.progress_display,
            |current: f64| current,
            move |display, requested: f64| {
                let clamped = requested.clamp(0.0, 1.0);
                display.set(clamped);
                let target = live_window.snapshot().map_or_else(
                    || duration_seconds.snapshot().max(0.0) * clamped,
                    |window| {
                        let start = window.seekable_start().as_secs_f64();
                        let span = window
                            .seekable_end()
                            .saturating_sub(window.seekable_start())
                            .as_secs_f64();
                        span.mul_add(clamped, start)
                    },
                );
                seek_target_seconds.set(target);
                seek_generation.with_mut(|generation| *generation = generation.wrapping_add(1));
            },
        )
    }
}

#[derive(Clone)]
struct SubtitleBindings {
    text: Binding<String>,
    track_labels: Binding<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeSubtitleTrack {
    label: String,
    source: RuntimeSubtitleSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeMediaItem {
    source: Url,
    delivery: Delivery,
    drm: Option<DrmConfiguration>,
    subtitle_tracks: Vec<RuntimeSubtitleTrack>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RuntimeSubtitleSource {
    Sidecar(SubtitleTrack),
    Embedded(EmbeddedSubtitleSourceTrack),
    Manifest(SelectableSubtitleTrack),
}

#[derive(Debug)]
enum UiUpdate {
    Event(VideoEvent),
    SeekRequest(Duration),
    Duration(f64),
    Buffering(bool),
    Playing(bool),
    AudioTracks(Vec<AudioTrackInfo>),
    VideoTracks(Vec<VideoTrackInfo>),
    Subtitle(String),
    SubtitleTracks(Vec<SubtitleTrackInfo>),
    LiveWindow(Option<LiveWindow>),
}

struct UiUpdatePort {
    updates: AsyncSender<UiUpdate>,
    progress: LatestSender<f64>,
    position: LatestSender<f64>,
}

struct UiUpdateReceivers {
    updates: AsyncReceiver<UiUpdate>,
    progress: AsyncReceiver<f64>,
    position: AsyncReceiver<f64>,
}

fn ui_update_channel() -> (UiUpdatePort, UiUpdateReceivers) {
    let (updates, update_receiver) = async_channel::unbounded();
    let (progress, progress_receiver) = latest_channel();
    let (position, position_receiver) = latest_channel();
    (
        UiUpdatePort {
            updates,
            progress,
            position,
        },
        UiUpdateReceivers {
            updates: update_receiver,
            progress: progress_receiver,
            position: position_receiver,
        },
    )
}

fn apply_ui_update(
    on_event: &OnEvent,
    playback: &PlaybackUiBindings,
    track_catalog: &Binding<TrackCatalog>,
    player: Option<&PlayerBindings>,
    subtitle: Option<&SubtitleBindings>,
    update: UiUpdate,
) {
    let Some(update) = apply_track_catalog_update(track_catalog, player, subtitle, update) else {
        return;
    };
    match update {
        UiUpdate::Event(event) => {
            let phase = match &event {
                VideoEvent::ReadyToPlay => Some(if playback.desired_playing.snapshot() {
                    PlaybackPhase::Playing
                } else {
                    PlaybackPhase::Ready
                }),
                VideoEvent::Ended => Some(PlaybackPhase::Ended),
                VideoEvent::Error { .. } => Some(PlaybackPhase::Failed),
                VideoEvent::Buffering => Some(PlaybackPhase::Buffering),
                VideoEvent::BufferingEnded => Some(if playback.desired_playing.snapshot() {
                    PlaybackPhase::Playing
                } else {
                    PlaybackPhase::Paused
                }),
                VideoEvent::PlaybackStateChanged { playing } => Some(if *playing {
                    PlaybackPhase::Playing
                } else {
                    PlaybackPhase::Paused
                }),
                _ => None,
            };
            if let Some(phase) = phase {
                playback.phase.set(phase);
            }
            emit_event(on_event, event);
        }
        UiUpdate::SeekRequest(position) => {
            let seconds = position.as_secs_f64();
            playback.seek_target_seconds.set(seconds);
            playback.position_seconds.set(seconds);
            if let Some(player) = player {
                player.seek_target_seconds.set(seconds);
            }
        }
        UiUpdate::Duration(value) => {
            playback.duration_seconds.set(value);
            if let Some(player) = player {
                player.duration_seconds.set(value);
            }
        }
        UiUpdate::Buffering(value) => {
            if value {
                playback.phase.set(PlaybackPhase::Buffering);
            }
            if let Some(player) = player {
                player.is_buffering.set(value);
            }
        }
        UiUpdate::Playing(value) => {
            playback.desired_playing.set(value);
            playback.phase.set(if value {
                PlaybackPhase::Playing
            } else {
                PlaybackPhase::Paused
            });
            if let Some(player) = player {
                player.is_playing.set(value);
            }
        }
        UiUpdate::Subtitle(value) => {
            if let Some(subtitle) = subtitle {
                subtitle.text.set(value);
            }
        }
        UiUpdate::LiveWindow(window) => {
            playback.live_window.set(window);
            if let Some(player) = player {
                player.live_window.set(window);
            }
        }
        UiUpdate::AudioTracks(_) | UiUpdate::VideoTracks(_) | UiUpdate::SubtitleTracks(_) => {
            unreachable!("track-catalog update must be consumed before UI-state dispatch")
        }
    }
}

fn apply_track_catalog_update(
    track_catalog: &Binding<TrackCatalog>,
    player: Option<&PlayerBindings>,
    subtitle: Option<&SubtitleBindings>,
    update: UiUpdate,
) -> Option<UiUpdate> {
    match update {
        UiUpdate::AudioTracks(value) => {
            track_catalog.with_mut(|catalog| {
                *catalog = std::mem::take(catalog).replacing_audio(value.clone());
            });
            if let Some(player) = player {
                player
                    .audio_track_labels
                    .set(audio_track_info_labels(&value));
            }
            None
        }
        UiUpdate::VideoTracks(value) => {
            track_catalog.with_mut(|catalog| {
                *catalog = std::mem::take(catalog).replacing_video(value.clone());
            });
            if let Some(player) = player {
                player
                    .video_track_labels
                    .set(video_track_info_labels(&value));
            }
            None
        }
        UiUpdate::SubtitleTracks(value) => {
            track_catalog.with_mut(|catalog| {
                *catalog = std::mem::take(catalog).replacing_subtitles(value.clone());
            });
            if let Some(subtitle) = subtitle {
                subtitle
                    .track_labels
                    .set(subtitle_track_info_labels(&value));
            }
            None
        }
        update => Some(update),
    }
}

fn start_ui_update_pump(
    receivers: UiUpdateReceivers,
    on_event: OnEvent,
    playback: PlaybackUiBindings,
    track_catalog: Binding<TrackCatalog>,
    player: Option<PlayerBindings>,
    subtitle: Option<SubtitleBindings>,
) {
    let progress_player = player.clone();
    spawn_local(async move {
        while let Ok(progress) = receivers.progress.recv().await {
            if let Some(player) = progress_player.as_ref() {
                player.progress_display.set(progress);
            }
        }
    })
    .detach();

    let position_playback = playback.clone();
    let position_player = player.clone();
    spawn_local(async move {
        while let Ok(position) = receivers.position.recv().await {
            position_playback.position_seconds.set(position);
            if let Some(player) = position_player.as_ref() {
                player.position_seconds.set(position);
            }
        }
    })
    .detach();

    spawn_local(async move {
        while let Ok(update) = receivers.updates.recv().await {
            apply_ui_update(
                &on_event,
                &playback,
                &track_catalog,
                player.as_ref(),
                subtitle.as_ref(),
                update,
            );
        }
    })
    .detach();
}

#[derive(Debug)]
enum FileAssetState {
    Unresolved,
    Downloading {
        path: PathBuf,
        receiver: Receiver<DownloadUpdate>,
        ready: bool,
    },
    Ready(PathBuf),
    Failed(String),
}

#[derive(Debug)]
enum DownloadUpdate {
    Ready,
    Progress {
        bytes_written: usize,
        total_bytes: Option<usize>,
    },
    Finished(PathBuf),
    Failed(String),
}

/// The options in `env`, or the platform defaults.
fn options(env: &Environment) -> VideoGpuOptions {
    env.get::<VideoGpuOptions>().cloned().unwrap_or_default()
}

fn prepare_runtime_source(
    source: &Computed<MediaItem>,
    track_catalog: &Binding<TrackCatalog>,
) -> (Computed<RuntimeMediaItem>, SubtitleBindings) {
    let source = runtime_media_item_signal(source);
    let item = waterui_core::Signal::snapshot(&source);
    let subtitle = initial_subtitle_bindings(&item, track_catalog);
    (source, subtitle)
}

struct PreparedPlayback {
    controller: PlayerController,
    source: Computed<RuntimeMediaItem>,
    subtitle: SubtitleBindings,
    subtitle_selection: Binding<SubtitleSelection>,
    audio_track_selection: Binding<AudioTrackSelection>,
    video_track_selection: Binding<VideoTrackSelection>,
    track_catalog: Binding<TrackCatalog>,
    has_next: Binding<bool>,
    has_previous: Binding<bool>,
    volume: Binding<Volume>,
    muted: Binding<bool>,
    playback_rate: Binding<f32>,
    preserve_pitch: Binding<bool>,
    playback_ui: PlaybackUiBindings,
    playback_policy: PlaybackPolicy,
    on_event: OnEvent,
}

fn prepare_playback(
    playback: PlaybackConfiguration<Option<BoundVideoEventHandler>>,
) -> PreparedPlayback {
    let PlaybackConfiguration {
        controller,
        source,
        subtitle_selection,
        audio_track_selection,
        video_track_selection,
        track_catalog,
        live_window,
        has_next,
        has_previous,
        volume,
        muted,
        playback_rate,
        preserve_pitch,
        desired_playing,
        seek_target_seconds,
        seek_generation,
        step_forward_generation,
        step_backward_generation,
        position_seconds,
        duration_seconds,
        phase,
        repeat,
        shuffle: _,
        playback_policy,
        on_event,
    } = playback;
    let on_event = on_event.map(shared_event_handler);
    let (source, subtitle) = prepare_runtime_source(&source, &track_catalog);
    PreparedPlayback {
        controller,
        source,
        subtitle,
        subtitle_selection,
        audio_track_selection,
        video_track_selection,
        track_catalog,
        has_next,
        has_previous,
        volume,
        muted,
        playback_rate,
        preserve_pitch,
        playback_ui: PlaybackUiBindings {
            desired_playing,
            seek_target_seconds,
            seek_generation,
            step_forward_generation,
            step_backward_generation,
            duration_seconds,
            position_seconds,
            live_window,
            phase,
            repeat,
        },
        playback_policy,
        on_event,
    }
}

/// The GPU player drawing a raw [`Video`](waterui_video::Video), configured by
/// the [`VideoGpuOptions`] in `env`.
pub fn video(env: &Environment, config: NativeVideoConfig) -> AnyView {
    let options = &options(env);
    let (playback, content_mode, projection) = config.into_parts();
    let PreparedPlayback {
        controller,
        source,
        subtitle,
        subtitle_selection,
        audio_track_selection,
        video_track_selection,
        track_catalog,
        has_next,
        has_previous,
        volume,
        muted,
        playback_rate,
        preserve_pitch,
        playback_ui,
        playback_policy,
        on_event,
    } = prepare_playback(playback);
    let (ui_updates, ui_receivers) = ui_update_channel();
    start_ui_update_pump(
        ui_receivers,
        on_event,
        playback_ui.clone(),
        track_catalog,
        None,
        Some(subtitle.clone()),
    );
    let initial_source = waterui_core::Signal::snapshot(&source).source;
    let first_frame_ledger = FirstFrameLedger::new::<waterui_video::Video>(env, &initial_source);
    let surface = VideoSurface::new(VideoSurfaceConfig {
        controller,
        playback: playback_ui,
        source,
        subtitle_selection,
        audio_track_selection,
        video_track_selection,
        has_next,
        has_previous,
        volume,
        muted,
        playback_rate,
        preserve_pitch,
        content_mode,
        projection,
        playback_policy,
        audio_output: options.audio_output.clone(),
        skip_silence: options.skip_silence.clone(),
        #[cfg(target_os = "android")]
        license_server: options.license_server.clone(),
        ui_updates,
        player: None,
        first_frame_ledger,
    });
    AnyView::new(overlay(surface, subtitle_banner(&subtitle.text)).alignment(Alignment::Bottom))
}

/// The GPU player drawing a [`VideoPlayer`](waterui_video::VideoPlayer) with
/// its controls, configured by the [`VideoGpuOptions`] in `env`.
pub fn video_player(env: &Environment, config: NativeVideoPlayerConfig) -> AnyView {
    let options = &options(env);
    let (playback, content_mode, projection, show_controls) = config.into_parts();
    let PreparedPlayback {
        controller,
        source,
        subtitle,
        subtitle_selection,
        audio_track_selection,
        video_track_selection,
        track_catalog,
        has_next,
        has_previous,
        volume,
        muted,
        playback_rate,
        preserve_pitch,
        playback_ui,
        playback_policy,
        on_event,
    } = prepare_playback(playback);
    let player = PlayerBindings {
        is_playing: playback_ui.desired_playing.clone(),
        progress_display: binding(0.0_f64),
        seek_target_seconds: playback_ui.seek_target_seconds.clone(),
        seek_generation: playback_ui.seek_generation.clone(),
        picture_in_picture_request: binding(0_u64),
        duration_seconds: playback_ui.duration_seconds.clone(),
        position_seconds: playback_ui.position_seconds.clone(),
        live_window: playback_ui.live_window.clone(),
        is_buffering: binding(false),
        playback_rate: playback_rate.clone(),
        preserve_pitch: preserve_pitch.clone(),
        audio_track_labels: binding(Vec::new()),
        video_track_labels: binding(Vec::new()),
    };
    let (ui_updates, ui_receivers) = ui_update_channel();
    start_ui_update_pump(
        ui_receivers,
        on_event.clone(),
        playback_ui.clone(),
        track_catalog,
        Some(player.clone()),
        Some(subtitle.clone()),
    );
    let initial_source = waterui_core::Signal::snapshot(&source).source;
    let first_frame_ledger =
        FirstFrameLedger::new::<waterui_video::VideoPlayer>(env, &initial_source);
    video_player_chrome(
        VideoSurfaceConfig {
            controller,
            playback: playback_ui,
            source,
            subtitle_selection,
            audio_track_selection,
            video_track_selection,
            has_next,
            has_previous,
            volume,
            muted,
            playback_rate,
            preserve_pitch,
            content_mode,
            projection,
            playback_policy,
            audio_output: options.audio_output.clone(),
            skip_silence: options.skip_silence.clone(),
            #[cfg(target_os = "android")]
            license_server: options.license_server.clone(),
            ui_updates,
            player: Some(player.clone()),
            first_frame_ledger,
        },
        &player,
        &subtitle,
        show_controls,
        on_event,
    )
}

fn initial_subtitle_bindings(
    item: &RuntimeMediaItem,
    track_catalog: &Binding<TrackCatalog>,
) -> SubtitleBindings {
    let tracks = runtime_subtitle_track_info(&item.subtitle_tracks);
    track_catalog.with_mut(|catalog| {
        *catalog = std::mem::take(catalog).replacing_subtitles(tracks.clone());
    });
    SubtitleBindings {
        text: binding(String::new()),
        track_labels: binding(subtitle_track_info_labels(&tracks)),
    }
}

fn video_player_chrome(
    surface_config: VideoSurfaceConfig,
    player: &PlayerBindings,
    subtitle: &SubtitleBindings,
    show_controls: bool,
    on_event: OnEvent,
) -> AnyView {
    let projection = surface_config.projection.clone();
    let controls = show_controls.then(|| {
        let progress = player.progress_control_binding();
        player_controls(
            PlayerControlBindings {
                controller: surface_config.controller.clone(),
                audio_track_labels: player.audio_track_labels.clone(),
                audio_track_selection: surface_config.audio_track_selection.clone(),
                video_track_labels: player.video_track_labels.clone(),
                video_track_selection: surface_config.video_track_selection.clone(),
                subtitle_track_labels: subtitle.track_labels.clone(),
                subtitle_selection: surface_config.subtitle_selection.clone(),
                has_previous: surface_config.has_previous.clone(),
                has_next: surface_config.has_next.clone(),
                is_playing: player.is_playing.clone(),
                progress,
                picture_in_picture_request: player.picture_in_picture_request.clone(),
                duration_seconds: player.duration_seconds.clone(),
                position_seconds: player.position_seconds.clone(),
                is_buffering: player.is_buffering.clone(),
                playback_rate: player.playback_rate.clone(),
                preserve_pitch: player.preserve_pitch.clone(),
                volume: surface_config.volume.clone(),
                muted: surface_config.muted.clone(),
            },
            on_event,
        )
    });
    let surface = spherical_interaction(VideoSurface::new(surface_config), &projection);
    if let Some(controls) = controls {
        let bottom_cluster = vstack((subtitle_banner(&subtitle.text), controls)).spacing(12.0);
        AnyView::new(overlay(surface, bottom_cluster).alignment(Alignment::Bottom))
    } else {
        AnyView::new(overlay(surface, subtitle_banner(&subtitle.text)).alignment(Alignment::Bottom))
    }
}

fn subtitle_track_label(track: &SubtitleTrack, index: usize) -> String {
    track
        .get_label()
        .filter(|label| !label.trim().is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            track.get_language().and_then(|language| {
                let trimmed = language.trim();
                (!trimmed.is_empty()).then_some(trimmed.to_owned())
            })
        })
        .unwrap_or_else(|| format!("Track {}", index + 1))
}

fn runtime_sidecar_subtitle_tracks(tracks: &[SubtitleTrack]) -> Vec<RuntimeSubtitleTrack> {
    tracks
        .iter()
        .enumerate()
        .map(|(index, track)| RuntimeSubtitleTrack {
            label: subtitle_track_label(track, index),
            source: RuntimeSubtitleSource::Sidecar(track.clone()),
        })
        .collect()
}

fn embedded_subtitle_track_label(
    track: &EmbeddedSubtitleSourceTrack,
    embedded_index: usize,
) -> String {
    let language = track.language.trim();
    if language.is_empty() || language == "und" {
        format!("Embedded {}", embedded_index + 1)
    } else {
        format!("Embedded {language}")
    }
}

fn runtime_embedded_subtitle_tracks(
    tracks: &[EmbeddedSubtitleSourceTrack],
) -> Vec<RuntimeSubtitleTrack> {
    tracks
        .iter()
        .enumerate()
        .map(|(index, track)| RuntimeSubtitleTrack {
            label: embedded_subtitle_track_label(track, index),
            source: RuntimeSubtitleSource::Embedded(track.clone()),
        })
        .collect()
}

fn runtime_manifest_subtitle_tracks(
    tracks: &[SelectableSubtitleTrack],
) -> Vec<RuntimeSubtitleTrack> {
    tracks
        .iter()
        .map(|track| RuntimeSubtitleTrack {
            label: track.label().to_owned(),
            source: RuntimeSubtitleSource::Manifest(track.clone()),
        })
        .collect()
}

fn runtime_subtitle_track_info(tracks: &[RuntimeSubtitleTrack]) -> Vec<SubtitleTrackInfo> {
    tracks
        .iter()
        .map(|track| match &track.source {
            RuntimeSubtitleSource::Sidecar(sidecar) => SubtitleTrackInfo::new(
                track.label.clone(),
                sidecar.get_language().map(ToOwned::to_owned),
                sidecar
                    .get_forced()
                    .then(|| String::from("forced-subtitle"))
                    .into_iter()
                    .collect(),
                sidecar.get_forced(),
                SubtitleTrackOrigin::Sidecar,
            ),
            RuntimeSubtitleSource::Embedded(embedded) => {
                let language = embedded.language.trim();
                SubtitleTrackInfo::new(
                    track.label.clone(),
                    (!language.is_empty() && language != "und").then(|| language.to_owned()),
                    Vec::new(),
                    false,
                    SubtitleTrackOrigin::Embedded,
                )
            }
            RuntimeSubtitleSource::Manifest(manifest) => SubtitleTrackInfo::new(
                track.label.clone(),
                manifest.language().map(ToOwned::to_owned),
                manifest.roles().to_vec(),
                manifest.is_forced(),
                SubtitleTrackOrigin::Manifest,
            ),
        })
        .collect()
}

fn selectable_audio_track_info(tracks: &[SelectableAudioTrack]) -> Vec<AudioTrackInfo> {
    tracks
        .iter()
        .map(|track| {
            AudioTrackInfo::new(
                track.label(),
                track.language().map(ToOwned::to_owned),
                track.roles().to_vec(),
            )
        })
        .collect()
}

fn selectable_video_track_info(tracks: &[SelectableVideoTrack]) -> Vec<VideoTrackInfo> {
    tracks
        .iter()
        .map(|track| {
            VideoTrackInfo::new(
                track.id(),
                track.label(),
                Some(track.bandwidth()),
                track.dimensions(),
                track.codecs().to_vec(),
                track.is_hdr(),
            )
        })
        .collect()
}

fn audio_track_info_labels(tracks: &[AudioTrackInfo]) -> Vec<String> {
    tracks
        .iter()
        .map(|track| track.label().to_owned())
        .collect()
}

fn video_track_info_labels(tracks: &[VideoTrackInfo]) -> Vec<String> {
    tracks
        .iter()
        .map(|track| track.label().to_owned())
        .collect()
}

fn subtitle_track_info_labels(tracks: &[SubtitleTrackInfo]) -> Vec<String> {
    tracks
        .iter()
        .map(|track| track.label().to_owned())
        .collect()
}

fn runtime_media_item(item: &MediaItem) -> RuntimeMediaItem {
    RuntimeMediaItem {
        source: item.source().clone(),
        delivery: item.get_delivery(),
        subtitle_tracks: runtime_sidecar_subtitle_tracks(item.subtitle_tracks()),
        drm: item.get_drm().cloned(),
    }
}

fn runtime_media_item_signal(source: &Computed<MediaItem>) -> Computed<RuntimeMediaItem> {
    source
        .map(|item| runtime_media_item(&item))
        .distinct()
        .computed()
}

fn select_default_subtitle_track_index(tracks: &[RuntimeSubtitleTrack]) -> Option<usize> {
    tracks
        .iter()
        .position(
            |track| matches!(&track.source, RuntimeSubtitleSource::Sidecar(sidecar) if sidecar.get_forced()),
        )
        .or_else(|| {
            tracks
                .iter()
                .position(|track| matches!(track.source, RuntimeSubtitleSource::Sidecar(_)))
        })
        .or_else(|| {
            tracks.iter().position(
                |track| matches!(&track.source, RuntimeSubtitleSource::Manifest(manifest) if manifest.is_forced()),
            )
        })
        .or_else(|| (!tracks.is_empty()).then_some(0))
}

const fn segmented_subtitle_track_selection(
    sidecar_track_count: usize,
    selection: SubtitleSelection,
) -> EngineSubtitleTrackSelection {
    match selection {
        SubtitleSelection::Auto | SubtitleSelection::Off if sidecar_track_count > 0 => {
            EngineSubtitleTrackSelection::Off
        }
        SubtitleSelection::Auto => EngineSubtitleTrackSelection::Auto,
        SubtitleSelection::Off => EngineSubtitleTrackSelection::Off,
        SubtitleSelection::Track(index) if index < sidecar_track_count => {
            EngineSubtitleTrackSelection::Off
        }
        SubtitleSelection::Track(index) => {
            EngineSubtitleTrackSelection::Track(index - sidecar_track_count)
        }
    }
}

fn resolve_selected_subtitle_index(
    tracks: &[RuntimeSubtitleTrack],
    selection: SubtitleSelection,
) -> Result<Option<usize>, String> {
    match selection {
        SubtitleSelection::Auto => Ok(select_default_subtitle_track_index(tracks)),
        SubtitleSelection::Off => Ok(None),
        SubtitleSelection::Track(index) => {
            if index < tracks.len() {
                Ok(Some(index))
            } else {
                Err(format!(
                    "subtitle track index {index} is out of range for {} tracks",
                    tracks.len()
                ))
            }
        }
    }
}

fn subtitle_selection_label(
    track_labels: &[String],
    selection: SubtitleSelection,
) -> Result<String, String> {
    match selection {
        SubtitleSelection::Auto => Ok(String::from("CC Auto")),
        SubtitleSelection::Off => Ok(String::from("CC Off")),
        SubtitleSelection::Track(index) => track_labels
            .get(index)
            .map(|label| format!("CC {label}"))
            .ok_or_else(|| {
                format!(
                    "subtitle track index {index} is out of range for {} tracks",
                    track_labels.len()
                )
            }),
    }
}

fn subtitle_accessibility_label(
    track_labels: &[String],
    selection: SubtitleSelection,
) -> Result<String, String> {
    match selection {
        SubtitleSelection::Auto => Ok(String::from("Subtitles automatic")),
        SubtitleSelection::Off => Ok(String::from("Subtitles off")),
        SubtitleSelection::Track(index) => track_labels
            .get(index)
            .map(|label| format!("Subtitles {label}"))
            .ok_or_else(|| {
                format!(
                    "subtitle track index {index} is out of range for {} tracks",
                    track_labels.len()
                )
            }),
    }
}

fn next_subtitle_selection(
    track_labels: &[String],
    selection: SubtitleSelection,
) -> Result<SubtitleSelection, String> {
    if track_labels.is_empty() {
        return Ok(SubtitleSelection::Off);
    }

    Ok(match selection {
        SubtitleSelection::Auto => SubtitleSelection::Off,
        SubtitleSelection::Off => SubtitleSelection::Track(0),
        SubtitleSelection::Track(index) => {
            if index >= track_labels.len() {
                return Err(format!(
                    "subtitle track index {index} is out of range for {} tracks",
                    track_labels.len()
                ));
            }
            if index + 1 < track_labels.len() {
                SubtitleSelection::Track(index + 1)
            } else {
                SubtitleSelection::Auto
            }
        }
    })
}

trait IndexedTrackSelection: Copy {
    fn automatic() -> Self;
    fn track(index: usize) -> Self;
    fn index(self) -> Option<usize>;
}

impl IndexedTrackSelection for AudioTrackSelection {
    fn automatic() -> Self {
        Self::Auto
    }

    fn track(index: usize) -> Self {
        Self::Track(index)
    }

    fn index(self) -> Option<usize> {
        match self {
            Self::Auto => None,
            Self::Track(index) => Some(index),
        }
    }
}

impl IndexedTrackSelection for VideoTrackSelection {
    fn automatic() -> Self {
        Self::Auto
    }

    fn track(index: usize) -> Self {
        Self::Track(index)
    }

    fn index(self) -> Option<usize> {
        match self {
            Self::Auto => None,
            Self::Track(index) => Some(index),
        }
    }
}

fn indexed_selection_label<S: IndexedTrackSelection>(
    track_labels: &[String],
    selection: S,
    automatic_label: &str,
    selected_prefix: &str,
    track_kind: &str,
) -> Result<String, String> {
    selection.index().map_or_else(
        || Ok(String::from(automatic_label)),
        |index| {
            track_labels.get(index).map_or_else(
                || {
                    Err(format!(
                        "{track_kind} track index {index} is out of range for {} tracks",
                        track_labels.len()
                    ))
                },
                |label| Ok(format!("{selected_prefix}{label}")),
            )
        },
    )
}

fn next_indexed_selection<S: IndexedTrackSelection>(
    track_labels: &[String],
    selection: S,
    track_kind: &str,
) -> Result<S, String> {
    if track_labels.is_empty() {
        return Ok(S::automatic());
    }

    Ok(match selection.index() {
        None => S::track(0),
        Some(index) => {
            if index >= track_labels.len() {
                return Err(format!(
                    "{track_kind} track index {index} is out of range for {} tracks",
                    track_labels.len()
                ));
            }
            if index + 1 < track_labels.len() {
                S::track(index + 1)
            } else {
                S::automatic()
            }
        }
    })
}

fn audio_selection_label(
    track_labels: &[String],
    selection: AudioTrackSelection,
) -> Result<String, String> {
    indexed_selection_label(track_labels, selection, "Audio Auto", "Audio ", "audio")
}

fn audio_accessibility_label(
    track_labels: &[String],
    selection: AudioTrackSelection,
) -> Result<String, String> {
    indexed_selection_label(
        track_labels,
        selection,
        "Audio track automatic",
        "Audio track ",
        "audio",
    )
}

fn next_audio_selection(
    track_labels: &[String],
    selection: AudioTrackSelection,
) -> Result<AudioTrackSelection, String> {
    next_indexed_selection(track_labels, selection, "audio")
}

fn video_selection_label(
    track_labels: &[String],
    selection: VideoTrackSelection,
) -> Result<String, String> {
    indexed_selection_label(track_labels, selection, "Quality Auto", "Quality ", "video")
}

fn video_accessibility_label(
    track_labels: &[String],
    selection: VideoTrackSelection,
) -> Result<String, String> {
    indexed_selection_label(
        track_labels,
        selection,
        "Video quality automatic",
        "Video quality ",
        "video",
    )
}

fn next_video_selection(
    track_labels: &[String],
    selection: VideoTrackSelection,
) -> Result<VideoTrackSelection, String> {
    next_indexed_selection(track_labels, selection, "video")
}

fn subtitle_banner(subtitle_text: &Binding<String>) -> impl View + use<> {
    Text::display(subtitle_text.clone())
        .footnote()
        .color(Color::srgb(255, 255, 255))
        .background_color(Color::srgb(0, 0, 0))
}

fn picture_in_picture_button(request: &Binding<u64>) -> impl View + use<> {
    #[cfg(any(target_os = "android", target_os = "ios", target_os = "macos"))]
    {
        With::new(
            button("PiP").a11y_label("Enter picture in picture").action(
                |State(request): State<Binding<u64>>| {
                    request.with_mut(|request| *request = request.wrapping_add(1));
                },
            ),
            State(request.clone()),
        )
    }

    #[cfg(not(any(target_os = "android", target_os = "ios", target_os = "macos")))]
    {
        let _ = request;
    }
}

fn player_controls(bindings: PlayerControlBindings, on_event: OnEvent) -> impl View {
    let PlayerControlBindings {
        controller,
        audio_track_labels,
        audio_track_selection,
        video_track_labels,
        video_track_selection,
        subtitle_track_labels,
        subtitle_selection,
        has_previous,
        has_next,
        is_playing,
        progress,
        picture_in_picture_request,
        duration_seconds,
        position_seconds,
        is_buffering,
        playback_rate,
        preserve_pitch,
        volume,
        muted,
    } = bindings;
    let volume_level = Binding::mapping(
        &volume,
        |current| f64::from(current.level()),
        |volume_binding, level| {
            volume_binding.set(Volume::new(
                f64_to_f32(level, "volume slider level").clamp(0.0, 1.0),
            ));
        },
    );

    let audio_toggle = audio_track_toggle(audio_track_labels, audio_track_selection);
    let subtitle_toggle = subtitle_track_toggle(subtitle_track_labels, subtitle_selection);
    let video_toggle = video_track_toggle(video_track_labels, video_track_selection);

    let speed_controls = speed_controls(&playback_rate, &preserve_pitch);
    let transport = transport_controls(
        TransportBindings {
            controller,
            has_previous,
            has_next,
            is_playing,
            progress: progress.clone(),
            picture_in_picture_request,
            duration_seconds: duration_seconds.clone(),
            muted,
            volume_level,
            audio_toggle: AnyView::new(audio_toggle),
            video_toggle: AnyView::new(video_toggle),
            subtitle_toggle: AnyView::new(subtitle_toggle),
            speed_controls: AnyView::new(speed_controls),
        },
        on_event,
    );

    let timeline = timeline_view(&position_seconds, &duration_seconds, &is_buffering);

    vstack((
        timeline,
        slider("Playback position", &progress).hide_label(),
        transport,
    ))
    .spacing(8.0)
}

fn audio_track_toggle(
    track_labels: Binding<Vec<String>>,
    selection: Binding<AudioTrackSelection>,
) -> impl View {
    let state = track_labels.zip(&selection);
    With::new(
        With::new(
            button(Text::display(state.clone().map(|(labels, selection)| {
                audio_selection_label(&labels, selection).unwrap_or_else(|message| message)
            })))
            .a11y_label(Text::display(state.map(|(labels, selection)| {
                audio_accessibility_label(&labels, selection).unwrap_or_else(|message| message)
            })))
            .action(
                |State(selection): State<Binding<AudioTrackSelection>>,
                 State(labels): State<Binding<Vec<String>>>| {
                    let next = next_audio_selection(&labels.snapshot(), selection.snapshot())
                        .expect("audio selection state must resolve");
                    selection.set(next);
                },
            ),
            State(selection),
        ),
        State(track_labels),
    )
}

fn video_track_toggle(
    track_labels: Binding<Vec<String>>,
    selection: Binding<VideoTrackSelection>,
) -> impl View {
    let state = track_labels.zip(&selection);
    With::new(
        With::new(
            button(Text::display(state.clone().map(|(labels, selection)| {
                video_selection_label(&labels, selection).unwrap_or_else(|message| message)
            })))
            .a11y_label(Text::display(state.map(|(labels, selection)| {
                video_accessibility_label(&labels, selection).unwrap_or_else(|message| message)
            })))
            .action(
                |State(selection): State<Binding<VideoTrackSelection>>,
                 State(labels): State<Binding<Vec<String>>>| {
                    let next = next_video_selection(&labels.snapshot(), selection.snapshot())
                        .expect("video selection state must resolve");
                    selection.set(next);
                },
            ),
            State(selection),
        ),
        State(track_labels),
    )
}

fn subtitle_track_toggle(
    track_labels: Binding<Vec<String>>,
    selection: Binding<SubtitleSelection>,
) -> impl View {
    let state = track_labels.zip(&selection);
    With::new(
        With::new(
            button(Text::display(state.clone().map(|(labels, selection)| {
                subtitle_selection_label(&labels, selection).unwrap_or_else(|message| message)
            })))
            .a11y_label(Text::display(state.map(|(labels, selection)| {
                subtitle_accessibility_label(&labels, selection).unwrap_or_else(|message| message)
            })))
            .action(
                |State(selection): State<Binding<SubtitleSelection>>,
                 State(labels): State<Binding<Vec<String>>>| {
                    let next = next_subtitle_selection(&labels.snapshot(), selection.snapshot())
                        .expect("subtitle selection state must resolve");
                    selection.set(next);
                },
            ),
            State(selection),
        ),
        State(track_labels),
    )
}

fn transport_controls(bindings: TransportBindings, on_event: OnEvent) -> impl View {
    let TransportBindings {
        controller,
        has_previous,
        has_next,
        is_playing,
        progress,
        picture_in_picture_request,
        duration_seconds,
        muted,
        volume_level,
        audio_toggle,
        video_toggle,
        subtitle_toggle,
        speed_controls,
    } = bindings;
    let previous_controller = controller.clone();
    let previous_on_event = on_event.clone();
    let previous_items = has_previous.map(|enabled| {
        enabled
            .then_some(SelfId::new(0usize))
            .into_iter()
            .collect::<Vec<_>>()
    });
    let previous_button = HStack::for_each(
        SignalCollection::new(previous_items),
        move |_item: SelfId<usize>| {
            button("Previous").action({
                let on_event = previous_on_event.clone();
                let controller = previous_controller.clone();
                move || {
                    request_previous(&controller);
                    emit_event(&on_event, VideoEvent::PreviousRequested);
                }
            })
        },
    );
    let next_controller = controller;
    let next_on_event = on_event;
    let next_items = has_next.map(|enabled| {
        enabled
            .then_some(SelfId::new(1usize))
            .into_iter()
            .collect::<Vec<_>>()
    });
    let next_button = HStack::for_each(
        SignalCollection::new(next_items),
        move |_item: SelfId<usize>| {
            button("Next").action({
                let on_event = next_on_event.clone();
                let controller = next_controller.clone();
                move || {
                    request_next(&controller);
                    emit_event(&on_event, VideoEvent::NextRequested);
                }
            })
        },
    );

    let primary = hstack((
        previous_button,
        seek_button("Back 10", progress.clone(), duration_seconds.clone(), -10.0),
        play_pause_button(is_playing),
        seek_button("Forward 10", progress, duration_seconds, 10.0),
        next_button,
    ))
    .spacing(8.0);

    let volume_controls = hstack((
        mute_button(&muted),
        Frame::new(slider("Volume", &volume_level).hide_label()).width(160.0),
        picture_in_picture_button(&picture_in_picture_request),
    ))
    .spacing(8.0);
    let playback_options =
        hstack((video_toggle, audio_toggle, subtitle_toggle, speed_controls)).spacing(8.0);
    let secondary = vstack((volume_controls, playback_options)).spacing(8.0);

    vstack((primary, secondary)).spacing(8.0)
}

fn request_next(controller: &PlayerController) {
    controller
        .next()
        .expect("enabled next control must resolve a playlist item");
}

fn request_previous(controller: &PlayerController) {
    controller
        .previous()
        .expect("enabled previous control must resolve a playlist item");
}

fn seek_button(
    label: &'static str,
    progress: Binding<f64>,
    duration: Binding<f64>,
    seconds: f64,
) -> impl View {
    let accessibility_label = if seconds.is_sign_negative() {
        "Rewind 10 seconds"
    } else {
        "Forward 10 seconds"
    };
    With::new(
        With::new(
            button(label).a11y_label(accessibility_label).action(
                move |State(value): State<Binding<f64>>, State(duration): State<Binding<f64>>| {
                    let duration = duration.snapshot();
                    if duration <= f64::EPSILON {
                        return;
                    }

                    let delta = (seconds.abs() / duration).min(1.0);
                    let requested = if seconds.is_sign_negative() {
                        value.snapshot() - delta
                    } else {
                        value.snapshot() + delta
                    };
                    value.set(requested.clamp(0.0, 1.0));
                },
            ),
            State(progress),
        ),
        State(duration),
    )
}

fn play_pause_button(is_playing: Binding<bool>) -> impl View {
    With::new(
        button(Text::display(
            is_playing
                .clone()
                .map(|playing| if playing { "Pause" } else { "Play" }),
        ))
        .action(|State(playing): State<Binding<bool>>| {
            playing.toggle();
        }),
        State(is_playing),
    )
}

fn mute_button(muted: &Binding<bool>) -> impl View + use<> {
    let action_binding = muted.clone();
    button(Text::display(
        muted
            .clone()
            .map(|is_muted| if is_muted { "Unmute" } else { "Mute" }),
    ))
    .action(move || action_binding.toggle())
}

fn speed_controls(
    playback_rate: &Binding<f32>,
    preserve_pitch: &Binding<bool>,
) -> impl View + use<> {
    let playback_rate_label = playback_rate
        .clone()
        .map(|rate| format!("Playback speed {:.1} times", clamp_playback_rate(rate)));
    let preserve_pitch_label = preserve_pitch.clone().map(|enabled| {
        if enabled {
            "Disable pitch preservation"
        } else {
            "Enable pitch preservation"
        }
    });
    hstack((
        With::new(
            button(Text::display(
                playback_rate
                    .clone()
                    .map(|rate| format!("{:.1}x", clamp_playback_rate(rate))),
            ))
            .a11y_label(Text::display(playback_rate_label))
            .action(|State(rate): State<Binding<f32>>| {
                let next = match rate.snapshot() {
                    current if current < 0.75 => 1.0,
                    current if current < 1.25 => 1.5,
                    current if current < 1.75 => 2.0,
                    _ => 0.5,
                };
                rate.set(next);
            }),
            State(playback_rate.clone()),
        ),
        With::new(
            button(Text::display(
                preserve_pitch.clone().map(
                    |enabled| {
                        if enabled { "Pitch On" } else { "Pitch Off" }
                    },
                ),
            ))
            .a11y_label(Text::display(preserve_pitch_label))
            .action(|State(enabled): State<Binding<bool>>| enabled.toggle()),
            State(preserve_pitch.clone()),
        ),
    ))
    .spacing(8.0)
}

fn timeline_view(
    position_seconds: &Binding<f64>,
    duration_seconds: &Binding<f64>,
    is_buffering: &Binding<bool>,
) -> impl View + use<> {
    Text::display(
        position_seconds
            .zip(duration_seconds)
            .zip(is_buffering)
            .map(|((position, duration), is_buffering)| {
                let status = if is_buffering { "  (Buffering)" } else { "" };
                format!(
                    "{} / {}{}",
                    format_timestamp(position),
                    format_timestamp(duration.max(0.0)),
                    status
                )
            }),
    )
    .footnote()
}

fn format_timestamp(seconds: f64) -> String {
    let total = f64_to_u64(seconds.max(0.0).round(), "timestamp seconds");
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;

    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes:02}:{secs:02}")
    }
}

fn progress_for_position(duration: Duration, position: Duration) -> f64 {
    if duration.is_zero() {
        0.0
    } else {
        (position.as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0)
    }
}

fn new_picture_in_picture_host_id() -> PictureInPictureHostId {
    loop {
        let uuid_bytes = *Uuid::new_v4().as_bytes();
        let raw = u64::from_le_bytes(
            uuid_bytes[..8]
                .try_into()
                .expect("UUID v4 byte slice must have eight bytes"),
        );
        if let Some(raw) = std::num::NonZeroU64::new(raw) {
            return PictureInPictureHostId::new(raw);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct SphericalGestureAnchor {
    yaw: Angle,
    pitch: Angle,
    vertical_field_of_view: Angle,
}

impl SphericalGestureAnchor {
    fn read(viewport: &SphericalViewport) -> Self {
        Self {
            yaw: viewport.yaw(),
            pitch: viewport.pitch(),
            vertical_field_of_view: viewport.vertical_field_of_view(),
        }
    }
}

fn spherical_interaction(view: impl View, projection: &VideoProjection) -> AnyView {
    let VideoProjection::Equirectangular(projection) = projection else {
        return AnyView::new(view);
    };
    let viewport = projection.viewport().clone();
    let anchor = binding(SphericalGestureAnchor::read(&viewport));
    let gesture = DragGesture::new(0.0).simultaneously_with(MagnificationGesture::new(1.0));
    AnyView::new(Metadata::new(
        view,
        GestureObserver::new(gesture, move |event: GestureEvent| match event {
            GestureEvent::Drag(event) => match event.phase() {
                GesturePhase::Started => anchor.set(SphericalGestureAnchor::read(&viewport)),
                GesturePhase::Updated => {
                    let start = anchor.snapshot();
                    let yaw_delta =
                        Angle::degrees(event.translation().x * SPHERICAL_GESTURE_DEGREES_PER_POINT);
                    let pitch_delta =
                        Angle::degrees(event.translation().y * SPHERICAL_GESTURE_DEGREES_PER_POINT);
                    viewport.set_orientation(
                        start.yaw - yaw_delta,
                        (start.pitch - pitch_delta).clamp(-Angle::QUARTER, Angle::QUARTER),
                    );
                }
                GesturePhase::Ended | GesturePhase::Cancelled => {}
            },
            GestureEvent::Magnification(event) => match event.phase() {
                GesturePhase::Started => anchor.set(SphericalGestureAnchor::read(&viewport)),
                GesturePhase::Updated => {
                    let start = anchor.snapshot();
                    viewport.set_vertical_field_of_view(Angle::degrees(
                        (start.vertical_field_of_view.to_degrees() / event.scale())
                            .clamp(30.0, 120.0),
                    ));
                }
                GesturePhase::Ended | GesturePhase::Cancelled => {}
            },
            _ => {}
        }),
    ))
}

/// Why a video source failed to produce its first frame, as reported to a capture.
#[derive(Debug)]
struct VideoLoadError(String);

impl fmt::Display for VideoLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for VideoLoadError {}

/// Owes the current video source's first presented frame to a capture
/// [`ContentLedger`], if the mount environment carries one.
struct FirstFrameLedger {
    env: Environment,
    owe: fn(&Environment, String) -> Option<OwedContent>,
    owed: Option<OwedContent>,
}

impl FirstFrameLedger {
    fn new<V: 'static>(env: &Environment, initial_source: &Url) -> Self {
        let owe: fn(&Environment, String) -> Option<OwedContent> =
            |env, detail| ContentLedger::owe::<V>(env, detail);
        let owed = owe(env, initial_source.as_str().to_owned());
        Self {
            env: env.clone(),
            owe,
            owed,
        }
    }

    fn reset_for_source(&mut self, source: &Url) {
        // Register the replacement entry before dropping the earlier one so
        // the ledger's pending count never dips to zero mid-transition.
        let replacement = (self.owe)(&self.env, source.as_str().to_owned());
        self.owed = replacement;
    }

    fn fulfil(&mut self) {
        if let Some(owed) = self.owed.take() {
            owed.fulfil();
        }
    }

    fn fail(&mut self, message: impl Into<String>) {
        if let Some(owed) = self.owed.take() {
            owed.fail(VideoLoadError(message.into()));
        }
    }
}

struct VideoSurface {
    renderer: Rc<RefCell<VideoRenderer>>,
    #[cfg(target_os = "android")]
    android_surface_bridge: AndroidVideoSurfaceBridge,
}

struct VideoSurfaceConfig {
    controller: PlayerController,
    playback: PlaybackUiBindings,
    source: Computed<RuntimeMediaItem>,
    subtitle_selection: Binding<SubtitleSelection>,
    audio_track_selection: Binding<AudioTrackSelection>,
    video_track_selection: Binding<VideoTrackSelection>,
    has_next: Binding<bool>,
    has_previous: Binding<bool>,
    volume: Binding<Volume>,
    muted: Binding<bool>,
    playback_rate: Binding<f32>,
    preserve_pitch: Binding<bool>,
    content_mode: Option<ContentMode>,
    projection: VideoProjection,
    playback_policy: PlaybackPolicy,
    audio_output: AudioOutput,
    skip_silence: Binding<bool>,
    #[cfg(target_os = "android")]
    license_server: waterkit_video::AnyLicenseServer,
    ui_updates: UiUpdatePort,
    player: Option<PlayerBindings>,
    first_frame_ledger: FirstFrameLedger,
}

impl VideoSurface {
    fn new(config: VideoSurfaceConfig) -> Self {
        let picture_in_picture_host_id = new_picture_in_picture_host_id();
        #[cfg(target_os = "android")]
        let (android_surface_bridge, video_surface_receiver) = video_surface_channel();
        #[cfg(target_os = "android")]
        let renderer =
            VideoRenderer::new(picture_in_picture_host_id, config, video_surface_receiver);
        #[cfg(not(target_os = "android"))]
        let renderer = VideoRenderer::new(picture_in_picture_host_id, config);
        let renderer = Rc::new(RefCell::new(renderer));
        {
            let mut renderer = renderer.borrow_mut();
            renderer.install_spherical_projection_watchers();
            renderer.ensure_picture_in_picture_command_poller();
        }
        VideoRenderer::install_pump(&renderer);
        Self {
            renderer,
            #[cfg(target_os = "android")]
            android_surface_bridge,
        }
    }
}

impl fmt::Debug for VideoSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoSurface").finish_non_exhaustive()
    }
}

impl View for VideoSurface {
    fn body(self, _env: &Environment) -> impl View {
        let spherical = self.renderer.borrow().projection.is_spherical();
        let content_mode = self.renderer.borrow().content_mode;
        let fill = matches!(content_mode, Some(ContentMode::Fill));
        // A spherical video is a viewport into its sphere and has no picture
        // aspect to keep, so it fills its proposal in every content mode.
        let fit = (content_mode == Some(ContentMode::Fit) && !spherical)
            .then(|| self.renderer.borrow().size.clone());
        // Planar video presents as the view's own engine layer through an
        // external frame: decoded planes are sampled in place, eligible for
        // system-compositor promotion. Spherical projection and aspect-fill
        // crop express transforms the layer cannot, so those modes run the
        // frame through a warp content on a GPU content view instead.
        let surface = if spherical || fill {
            let inbox = Arc::new(Mutex::new(WarpInbox::default()));
            self.renderer.borrow_mut().warp_inbox = Some(inbox.clone());
            AnyView::new(Metadata::new(
                GpuView::new(VideoWarpContent {
                    inbox,
                    pipeline: None,
                    sampler: None,
                    params: None,
                    bind_group_layout: None,
                    converter: None,
                    frame: None,
                    presented_serial: 0,
                }),
                Retain::new(self.renderer),
            ))
        } else {
            AnyView::new(ExternalFrameView::new(VideoExternalFrameSource {
                renderer: self.renderer,
            }))
        };
        #[cfg(target_os = "android")]
        let surface = AnyView::new(AndroidVideoSurfaceHost::new(
            surface,
            self.android_surface_bridge,
        ));
        let picture = Metadata::new(
            Metadata::new(surface, AccessibilityRole::Image),
            AccessibilityLabel::new("Video content"),
        );
        match fit {
            Some(size) => size.fit(picture),
            None => AnyView::new(picture),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecoderDrain {
    Continue,
    Break,
    Return,
}

#[cfg(target_os = "android")]
#[derive(Debug, Clone, Copy)]
struct ProtectedPendingFrame {
    sequence: u64,
    presentation_time: Duration,
}

#[derive(Debug, Default)]
struct AudioStateFlags {
    resume_after_focus_gain: bool,
    focus_ducked: bool,
}

#[derive(Default)]
struct PlaybackAudioState {
    player: Option<PlaybackAudio>,
    flags: AudioStateFlags,
    last_applied_volume: Option<f32>,
    last_applied_playback_rate: Option<f32>,
    last_applied_preserve_pitch: Option<bool>,
    last_applied_skip_silence: Option<bool>,
}

#[derive(Debug, Default)]
struct PlaybackFlags {
    first_frame_presented: bool,
    ready_sent: bool,
    ended_sent: bool,
    decoder_lifecycle: DecoderLifecycle,
}

#[derive(Debug)]
struct PlaybackObservability {
    source_selected_at: Instant,
    first_frame_at: Option<Instant>,
    active_rebuffer_started_at: Option<Instant>,
    rebuffer_count: u64,
    rebuffer_duration: Duration,
    dropped_video_frames: u64,
    observed_network_throughput: Option<NonZeroU64>,
    bandwidth_estimator: BandwidthEstimator,
    progressive_sample: Option<(usize, Instant)>,
    last_report_at: Option<Instant>,
}

impl PlaybackObservability {
    const fn new(initial_bandwidth: NonZeroU64, now: Instant) -> Self {
        Self {
            source_selected_at: now,
            first_frame_at: None,
            active_rebuffer_started_at: None,
            rebuffer_count: 0,
            rebuffer_duration: Duration::ZERO,
            dropped_video_frames: 0,
            observed_network_throughput: None,
            bandwidth_estimator: BandwidthEstimator::new(initial_bandwidth),
            progressive_sample: None,
            last_report_at: None,
        }
    }

    const fn reset(&mut self, initial_bandwidth: NonZeroU64, now: Instant) {
        *self = Self::new(initial_bandwidth, now);
    }

    const fn begin_progressive_transfer(&mut self, now: Instant) {
        self.progressive_sample = Some((0, now));
    }

    fn record_progressive_transfer(&mut self, bytes_written: usize, now: Instant) {
        let Some((previous_bytes, previous_at)) = self.progressive_sample else {
            self.progressive_sample = Some((bytes_written, now));
            return;
        };
        let transferred = bytes_written.saturating_sub(previous_bytes);
        let elapsed = now.saturating_duration_since(previous_at);
        self.progressive_sample = Some((bytes_written, now));
        let Some(transferred) = u64::try_from(transferred).ok().and_then(NonZeroU64::new) else {
            return;
        };
        if elapsed.is_zero() {
            return;
        }
        self.bandwidth_estimator
            .add_sample(transferred, elapsed)
            .expect("non-zero progressive bandwidth samples must be valid");
        self.observed_network_throughput = Some(self.bandwidth_estimator.estimate());
    }

    const fn record_network_throughput(&mut self, bits_per_second: NonZeroU64) {
        self.observed_network_throughput = Some(bits_per_second);
    }

    const fn record_dropped_video_frame(&mut self) {
        self.dropped_video_frames = self.dropped_video_frames.saturating_add(1);
    }

    const fn record_first_frame(&mut self, now: Instant) {
        if self.first_frame_at.is_none() {
            self.first_frame_at = Some(now);
        }
    }

    fn record_buffering(&mut self, buffering: bool, count_as_rebuffer: bool, now: Instant) {
        if buffering {
            if count_as_rebuffer && self.active_rebuffer_started_at.is_none() {
                self.rebuffer_count = self.rebuffer_count.saturating_add(1);
                self.active_rebuffer_started_at = Some(now);
            }
            return;
        }
        if let Some(started_at) = self.active_rebuffer_started_at.take() {
            self.rebuffer_duration = self
                .rebuffer_duration
                .saturating_add(now.saturating_duration_since(started_at));
        }
    }

    fn should_report(&self, now: Instant) -> bool {
        self.first_frame_at.is_some()
            && self
                .last_report_at
                .is_none_or(|last| now.saturating_duration_since(last) >= METRICS_REPORT_INTERVAL)
    }

    fn snapshot(
        &self,
        now: Instant,
        position: Duration,
        buffered_ahead: Duration,
        av_drift_ms: Option<f32>,
    ) -> PlaybackMetrics {
        let first_frame_at = self
            .first_frame_at
            .expect("metrics snapshots require a presented first frame");
        let active_rebuffer_duration = self
            .active_rebuffer_started_at
            .map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
        let mut metrics = PlaybackMetrics::new(
            position,
            buffered_ahead,
            first_frame_at.saturating_duration_since(self.source_selected_at),
        )
        .dropped_video_frames(self.dropped_video_frames)
        .rebuffering(
            self.rebuffer_count,
            self.rebuffer_duration
                .saturating_add(active_rebuffer_duration),
        );
        if let Some(av_drift_ms) = av_drift_ms {
            metrics = metrics.av_drift_ms(av_drift_ms);
        }
        if let Some(bits_per_second) = self.observed_network_throughput {
            metrics = metrics.observed_network_throughput(bits_per_second);
        }
        metrics
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum DecoderLifecycle {
    #[default]
    Active,
    Exhausted,
    Failed,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum CompletionState {
    #[default]
    Pending,
    Complete,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ErrorReportState {
    #[default]
    Clear,
    Reported,
}

#[derive(Debug, Default)]
struct SourceFlags {
    embedded_subtitle_tracks: CompletionState,
    manifest_subtitle_tracks: CompletionState,
    source_error: ErrorReportState,
    subtitle_error: ErrorReportState,
}

#[derive(Debug)]
struct ControlFlags {
    is_buffering: bool,
    play_requested: bool,
    seek_inflight: bool,
}

impl ControlFlags {
    const fn initial(play_requested: bool) -> Self {
        Self {
            is_buffering: false,
            play_requested,
            seek_inflight: false,
        }
    }
}

struct PictureInPictureCommands {
    stream: PictureInPictureCommandStream,
    poller: Option<RedrawCommandPoller<PictureInPictureCommand>>,
}

struct InitialPlaybackState {
    item: RuntimeMediaItem,
    play_requested: bool,
    playback_rate: f32,
    subtitle_selection: SubtitleSelection,
    audio_track_selection: AudioTrackSelection,
    video_track_selection: VideoTrackSelection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameStepDirection {
    Forward,
    Backward,
}

struct PresentedFrameHistory {
    entries: VecDeque<Duration>,
    retention: Duration,
}

impl PresentedFrameHistory {
    const fn new(retention: Duration) -> Self {
        Self {
            entries: VecDeque::new(),
            retention,
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn record(&mut self, presentation_time: Duration) {
        match self.entries.back().copied() {
            Some(current) if current == presentation_time => return,
            Some(current) if presentation_time < current => self.entries.clear(),
            Some(_) | None => {}
        }
        self.entries.push_back(presentation_time);
        while self
            .entries
            .front()
            .is_some_and(|oldest| presentation_time.saturating_sub(*oldest) > self.retention)
        {
            self.entries.pop_front();
        }
    }

    fn rewind(&mut self) -> Option<Duration> {
        if self.entries.len() < 2 {
            return None;
        }
        self.entries.pop_back();
        self.entries.back().copied()
    }
}

impl InitialPlaybackState {
    fn read(config: &VideoSurfaceConfig) -> Self {
        Self {
            item: waterui_core::Signal::snapshot(&config.source),
            play_requested: config.playback.desired_playing.snapshot(),
            playback_rate: clamp_playback_rate(config.playback_rate.snapshot()),
            subtitle_selection: config.subtitle_selection.snapshot(),
            audio_track_selection: config.audio_track_selection.snapshot(),
            video_track_selection: config.video_track_selection.snapshot(),
        }
    }
}

impl PictureInPictureCommands {
    fn new(host_id: PictureInPictureHostId) -> Self {
        Self {
            stream: PictureInPictureCommandStream::new(host_id),
            poller: None,
        }
    }
}

struct VideoRenderer {
    picture_in_picture_host_id: PictureInPictureHostId,
    controller: PlayerController,
    playback: PlaybackUiBindings,
    source_signal: Computed<RuntimeMediaItem>,
    source: Url,
    delivery: Delivery,
    drm: Option<DrmConfiguration>,
    sidecar_subtitle_tracks: Vec<RuntimeSubtitleTrack>,
    subtitle_tracks: Vec<RuntimeSubtitleTrack>,
    subtitle_selection: Binding<SubtitleSelection>,
    last_subtitle_selection: SubtitleSelection,
    audio_track_selection: Binding<AudioTrackSelection>,
    last_audio_track_selection: AudioTrackSelection,
    video_track_selection: Binding<VideoTrackSelection>,
    last_video_track_selection: VideoTrackSelection,
    active_subtitle_track: Option<usize>,
    has_next: Binding<bool>,
    has_previous: Binding<bool>,
    volume: Binding<Volume>,
    muted: Binding<bool>,
    playback_rate: Binding<f32>,
    preserve_pitch: Binding<bool>,
    content_mode: Option<ContentMode>,
    projection: VideoProjection,
    playback_policy: PlaybackPolicy,
    audio_output: AudioOutput,
    skip_silence: Binding<bool>,
    #[cfg(target_os = "android")]
    license_server: waterkit_video::AnyLicenseServer,
    ui_updates: UiUpdatePort,
    player: Option<PlayerBindings>,
    first_frame_ledger: FirstFrameLedger,
    decode_worker: Option<DecoderWorker>,
    #[cfg(target_os = "android")]
    video_surface_receiver: AndroidVideoSurfaceReceiver,
    presenter: ExternalFramePresenter,
    color_profile: VideoColorInfo,
    color_profile_initialized: bool,
    spherical_projection_watchers: Vec<BoxWatcherGuard>,
    warp_inbox: Option<Arc<Mutex<WarpInbox>>>,
    warp_serial: Cell<u64>,
    viewport: Cell<Option<(u32, u32)>>,
    pending_frame: Option<EngineDecodedVideoFrame>,
    #[cfg(target_os = "android")]
    pending_protected_frame: Option<ProtectedPendingFrame>,
    video_dimensions: Option<(u32, u32)>,
    presented_frame_history: PresentedFrameHistory,
    pending_frame_step: Option<FrameStepDirection>,
    pending_forward_steps: u64,
    pending_backward_steps: u64,
    last_step_forward_generation: u64,
    last_step_backward_generation: u64,
    duration: Duration,
    live_window: Option<EngineLiveWindow>,
    live_playback_rate_range: Option<EngineLivePlaybackRateRange>,
    live_catch_up_rate: f32,
    source_path: Option<PathBuf>,
    audio: PlaybackAudioState,
    playback_output_path: PlaybackOutputPath,
    media_session: Option<MediaSessionState>,
    media_command_poller: Option<RedrawCommandPoller<MediaCommand>>,
    picture_in_picture_commands: PictureInPictureCommands,
    pump_wake_receiver: Option<AsyncReceiver<()>>,
    size: VideoSizeBindings,
    pump_wake_redraw: RedrawHandle,
    playback_flags: PlaybackFlags,
    playback_anchor_pts: Duration,
    playback_anchor_instant: Option<Instant>,
    pending_play_request_sync: Option<bool>,
    control_flags: ControlFlags,
    last_playing_state: bool,
    last_playback_rate: f32,
    last_reported_progress: f64,
    last_handled_picture_in_picture_request: Option<u64>,
    last_picture_in_picture_controller_state: Option<PictureInPictureControllerState>,
    last_picture_in_picture_active: Option<bool>,
    #[cfg(target_os = "android")]
    next_picture_in_picture_status_poll: Instant,
    last_handled_seek_generation: Option<u64>,
    pending_seek_request: Option<Duration>,
    last_seek_restart_at: Option<Instant>,
    source_asset: FileAssetState,
    subtitle_asset: Option<FileAssetState>,
    source_flags: SourceFlags,
    subtitle_cues: Vec<SubtitleCue>,
    timed_metadata: Vec<EngineTimedMetadata>,
    last_subtitle_text: Option<String>,
    download_generation: u64,
    decoder_waiting_for_download: Option<u64>,
    downloaded_bytes: usize,
    download_total_bytes: Option<usize>,
    last_reported_buffer_level_ms: Option<u32>,
    observability: PlaybackObservability,
}

trait PlaybackAudioControl {
    fn play(&self) -> Result<(), String>;
    fn pause(&self) -> Result<(), String>;
    fn set_volume(&self, volume: f32) -> Result<(), String>;
    fn set_playback_rate(&self, rate: f32) -> Result<(), String>;
    fn set_preserve_pitch(&self, preserve_pitch: bool) -> Result<(), String>;
    fn set_skip_silence(&self, enabled: bool) -> Result<(), String>;
    fn finish(&self) -> Result<(), String>;
    fn position(&self) -> Result<Duration, String>;
    fn buffered_duration(&self) -> Result<Duration, String>;
}

impl PlaybackAudioControl for StreamingAudioPlayer {
    fn play(&self) -> Result<(), String> {
        self.play().map_err(|error| error.to_string())
    }

    fn pause(&self) -> Result<(), String> {
        self.pause().map_err(|error| error.to_string())
    }

    fn set_volume(&self, volume: f32) -> Result<(), String> {
        self.set_volume(volume).map_err(|error| error.to_string())
    }

    fn set_playback_rate(&self, rate: f32) -> Result<(), String> {
        self.set_playback_rate(rate)
            .map_err(|error| error.to_string())
    }

    fn set_preserve_pitch(&self, preserve_pitch: bool) -> Result<(), String> {
        self.set_preserve_pitch(preserve_pitch)
            .map_err(|error| error.to_string())
    }

    fn set_skip_silence(&self, enabled: bool) -> Result<(), String> {
        self.set_skip_silence(enabled)
            .map_err(|error| error.to_string())
    }

    fn finish(&self) -> Result<(), String> {
        self.finish().map_err(|error| error.to_string())
    }

    fn position(&self) -> Result<Duration, String> {
        Ok(self.position())
    }

    fn buffered_duration(&self) -> Result<Duration, String> {
        Ok(self.buffered_duration())
    }
}

#[cfg(target_os = "android")]
impl PlaybackAudioControl for AndroidOffloadAudioController {
    fn play(&self) -> Result<(), String> {
        self.play().map_err(|error| error.to_string())
    }

    fn pause(&self) -> Result<(), String> {
        self.pause().map_err(|error| error.to_string())
    }

    fn set_volume(&self, volume: f32) -> Result<(), String> {
        self.set_volume(volume).map_err(|error| error.to_string())
    }

    fn set_playback_rate(&self, rate: f32) -> Result<(), String> {
        if (rate - NORMAL_PLAYBACK_RATE).abs() <= 0.001 {
            Ok(())
        } else {
            Err(format!(
                "required Android audio offload cannot apply playback rate {rate}"
            ))
        }
    }

    fn set_preserve_pitch(&self, _preserve_pitch: bool) -> Result<(), String> {
        Ok(())
    }

    fn set_skip_silence(&self, enabled: bool) -> Result<(), String> {
        if enabled {
            Err(String::from(
                "required Android audio offload cannot enable skip-silence",
            ))
        } else {
            Ok(())
        }
    }

    fn finish(&self) -> Result<(), String> {
        self.finish().map_err(|error| error.to_string())
    }

    fn position(&self) -> Result<Duration, String> {
        self.position().map_err(|error| error.to_string())
    }

    fn buffered_duration(&self) -> Result<Duration, String> {
        self.buffered_duration().map_err(|error| error.to_string())
    }
}

struct PlaybackAudio(Box<dyn PlaybackAudioControl>);

impl PlaybackAudio {
    fn new(player: StreamingAudioPlayer) -> Self {
        Self(Box::new(player))
    }

    #[cfg(target_os = "android")]
    fn new_offloaded(player: AndroidOffloadAudioController) -> Self {
        Self(Box::new(player))
    }

    fn play(&self) -> Result<(), String> {
        self.0.play()
    }

    fn pause(&self) -> Result<(), String> {
        self.0.pause()
    }

    fn stop(&self) {
        if let Err(error) = self.pause() {
            tracing::error!(%error, "failed to stop playback audio output");
        }
    }

    fn set_volume(&self, volume: f32) -> Result<(), String> {
        self.0.set_volume(volume)
    }

    fn set_playback_rate(&self, rate: f32) -> Result<(), String> {
        self.0.set_playback_rate(rate)
    }

    fn set_preserve_pitch(&self, preserve_pitch: bool) -> Result<(), String> {
        self.0.set_preserve_pitch(preserve_pitch)
    }

    fn set_skip_silence(&self, enabled: bool) -> Result<(), String> {
        self.0.set_skip_silence(enabled)
    }

    fn finish(&self) -> Result<(), String> {
        self.0.finish()
    }

    fn position(&self) -> Duration {
        self.0
            .position()
            .expect("playback audio clock query must succeed")
    }

    fn buffered_duration(&self) -> Duration {
        self.0
            .buffered_duration()
            .expect("playback audio buffer query must succeed")
    }
}

impl fmt::Debug for VideoRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoRenderer")
            .field("source", &self.source)
            .field("subtitle_track_count", &self.subtitle_tracks.len())
            .field("active_subtitle_track", &self.active_subtitle_track)
            .field("content_mode", &self.content_mode)
            .field("source_asset", &self.source_asset)
            .field("has_decode", &self.decode_worker.is_some())
            .field("has_pending_frame", &self.pending_frame.is_some())
            .finish_non_exhaustive()
    }
}

fn merge_timed_metadata(
    queue: &mut Vec<EngineTimedMetadata>,
    mut incoming: Vec<EngineTimedMetadata>,
) {
    queue.append(&mut incoming);
    queue.sort_by(|left, right| {
        left.presentation_time()
            .cmp(&right.presentation_time())
            .then_with(|| left.scheme_id_uri().cmp(right.scheme_id_uri()))
            .then_with(|| left.value().cmp(right.value()))
            .then_with(|| left.id().cmp(&right.id()))
            .then_with(|| left.message_data().cmp(right.message_data()))
    });
    queue.dedup();
}

fn take_due_timed_metadata(
    queue: &mut Vec<EngineTimedMetadata>,
    position: Duration,
) -> Vec<EngineTimedMetadata> {
    let due = queue.partition_point(|metadata| metadata.presentation_time() <= position);
    queue.drain(..due).collect()
}

impl VideoRenderer {
    #[expect(
        clippy::too_many_lines,
        reason = "renderer construction explicitly initializes every owned playback and GPU state field"
    )]
    fn new(
        picture_in_picture_host_id: PictureInPictureHostId,
        config: VideoSurfaceConfig,
        #[cfg(target_os = "android")] video_surface_receiver: AndroidVideoSurfaceReceiver,
    ) -> Self {
        let initial = InitialPlaybackState::read(&config);
        let VideoSurfaceConfig {
            controller,
            playback,
            source,
            subtitle_selection,
            audio_track_selection,
            video_track_selection,
            has_next,
            has_previous,
            volume,
            muted,
            playback_rate,
            preserve_pitch,
            content_mode,
            projection,
            playback_policy,
            audio_output,
            skip_silence,
            #[cfg(target_os = "android")]
            license_server,
            ui_updates,
            player,
            first_frame_ledger,
        } = config;
        assert!(
            !projection.is_spherical() || initial.item.drm.is_none(),
            "spherical projection cannot sample a platform-protected video surface"
        );
        let initial_step_forward_generation = playback.step_forward_generation.snapshot();
        let initial_step_backward_generation = playback.step_backward_generation.snapshot();
        let (pump_wake_sender, pump_wake_receiver) = async_channel::bounded(1);
        let pump_wake = pump_wake_sender;
        let pump_wake_redraw = RedrawHandle::new(move || {
            let _ = pump_wake.try_send(());
        });

        Self {
            picture_in_picture_host_id,
            controller,
            playback,
            source_signal: source,
            source: initial.item.source,
            delivery: initial.item.delivery,
            drm: initial.item.drm.clone(),
            subtitle_tracks: initial.item.subtitle_tracks.clone(),
            sidecar_subtitle_tracks: initial.item.subtitle_tracks,
            subtitle_selection,
            last_subtitle_selection: initial.subtitle_selection,
            audio_track_selection,
            last_audio_track_selection: initial.audio_track_selection,
            video_track_selection,
            last_video_track_selection: initial.video_track_selection,
            active_subtitle_track: None,
            has_next,
            has_previous,
            volume,
            muted,
            playback_rate,
            preserve_pitch,
            content_mode,
            projection,
            playback_policy,
            audio_output,
            skip_silence,
            #[cfg(target_os = "android")]
            license_server,
            ui_updates,
            player,
            first_frame_ledger,
            decode_worker: None,
            #[cfg(target_os = "android")]
            video_surface_receiver,
            presenter: ExternalFramePresenter::default(),
            color_profile: VideoColorInfo::default(),
            color_profile_initialized: false,
            spherical_projection_watchers: Vec::new(),
            warp_inbox: None,
            warp_serial: Cell::new(0),
            viewport: Cell::new(None),
            pending_frame: None,
            #[cfg(target_os = "android")]
            pending_protected_frame: None,
            video_dimensions: None,
            presented_frame_history: PresentedFrameHistory::new(
                playback_policy.network().maximum_prefetch_buffer(),
            ),
            pending_frame_step: None,
            pending_forward_steps: 0,
            pending_backward_steps: 0,
            last_step_forward_generation: initial_step_forward_generation,
            last_step_backward_generation: initial_step_backward_generation,
            duration: Duration::ZERO,
            live_window: None,
            live_playback_rate_range: None,
            live_catch_up_rate: NORMAL_PLAYBACK_RATE,
            source_path: None,
            audio: PlaybackAudioState::default(),
            playback_output_path: PlaybackOutputPath::DecodedPcmGpu,
            media_session: None,
            media_command_poller: None,
            picture_in_picture_commands: PictureInPictureCommands::new(picture_in_picture_host_id),
            pump_wake_receiver: Some(pump_wake_receiver),
            size: VideoSizeBindings::new(),
            pump_wake_redraw,
            playback_flags: PlaybackFlags::default(),
            playback_anchor_pts: Duration::ZERO,
            playback_anchor_instant: None,
            pending_play_request_sync: None,
            control_flags: ControlFlags::initial(initial.play_requested),
            last_playing_state: initial.play_requested,
            last_playback_rate: initial.playback_rate,
            last_reported_progress: 0.0,
            last_handled_picture_in_picture_request: Some(0),
            last_picture_in_picture_controller_state: None,
            last_picture_in_picture_active: Some(false),
            #[cfg(target_os = "android")]
            next_picture_in_picture_status_poll: Instant::now(),
            last_handled_seek_generation: None,
            pending_seek_request: None,
            last_seek_restart_at: None,
            source_asset: FileAssetState::Unresolved,
            subtitle_asset: None,
            source_flags: SourceFlags::default(),
            subtitle_cues: Vec::new(),
            timed_metadata: Vec::new(),
            last_subtitle_text: None,
            download_generation: 0,
            decoder_waiting_for_download: None,
            downloaded_bytes: 0,
            download_total_bytes: None,
            last_reported_buffer_level_ms: None,
            observability: PlaybackObservability::new(
                playback_policy.network().initial_bandwidth(),
                Instant::now(),
            ),
        }
    }

    fn push_ui_update(&self, update: UiUpdate) {
        let _ = self.ui_updates.updates.try_send(update);
    }

    fn push_progress_update(&self, progress: f64) {
        let _ = self.ui_updates.progress.send(progress);
    }

    fn push_position_update(&self, position: f64) {
        let _ = self.ui_updates.position.send(position);
    }

    fn ensure_media_command_poller(&mut self) {
        if self.media_command_poller.is_some() {
            return;
        }
        let Some(command_receiver) = self
            .media_session
            .as_ref()
            .map(MediaSessionState::command_receiver)
        else {
            return;
        };
        self.media_command_poller = Some(RedrawCommandPoller::spawn(
            command_receiver,
            self.pump_wake_redraw.clone(),
        ));
    }

    fn ensure_picture_in_picture_command_poller(&mut self) {
        if self.picture_in_picture_commands.poller.is_some() {
            return;
        }
        self.picture_in_picture_commands.poller = Some(RedrawCommandPoller::spawn(
            self.picture_in_picture_commands.stream.receiver(),
            self.pump_wake_redraw.clone(),
        ));
    }

    /// Installs the external-frame output the view's host built, together
    /// with the per-device uploader and linear-RGBA converter that write to
    /// it. Called by [`VideoExternalFrameSource::start`] when the host's
    /// layer is built and again after a device rebuild.
    fn start_output(&mut self, output: FrameOutput) {
        self.presenter.start(output);
        self.pump_wake_redraw.request_redraw();
    }

    /// Whether a presentation path exists: a live external-frame output, or
    /// the warp content's mailbox for spherical projection and cropped fill.
    fn can_present(&self) -> bool {
        self.warp_inbox.is_some() || self.presenter.is_live()
    }

    /// Publishes one decoded frame: its planes reach the engine untouched as
    /// an external frame through the output's mailbox, or enter the warp
    /// content's mailbox when the view needs a transform the system layer
    /// cannot express (spherical projection, aspect-fill crop).
    ///
    /// Returns `Ok(true)` once the frame actually reached a live presentation
    /// path, `Ok(false)` if the output retired before presentation, or `Err`
    /// if the frame violated the external-frame contract.
    fn present_decoded_frame(&mut self, decoded: EngineDecodedVideoFrame) -> Result<bool, String> {
        if self.warp_inbox.is_some() {
            self.queue_warp_frame(decoded);
            return Ok(true);
        }
        self.presenter.present(decoded)
    }

    /// Queues a decoded frame for the warp content. The frame crosses to the
    /// render thread intact — the content's uploader imports or writes its
    /// planes on the render device — so no copy happens on the UI thread.
    fn queue_warp_frame(&self, decoded: EngineDecodedVideoFrame) {
        let Some(inbox) = self.warp_inbox.as_ref() else {
            return;
        };
        self.sync_warp_params();
        let item = WarpInboxItem {
            serial: self.warp_serial.get() + 1,
            frame: decoded,
        };
        self.warp_serial.set(item.serial);
        let redraw = {
            let mut slot = lock_warp_inbox(inbox);
            slot.item = Some(item);
            slot.redraw.clone()
        };
        if let Some(redraw) = redraw {
            redraw.request_redraw();
        }
    }

    /// Interval until the next pump tick. Presentation-time scheduling needs
    /// the clock polled just before a pending frame goes due; everything else
    /// is event-driven through the pump's wake channel or a slow idle tick.
    fn next_pump_delay(&self) -> Duration {
        if let Some(presentation_time) = self.pending_video_presentation_time() {
            let due = presentation_time.saturating_sub(self.playback_position(Instant::now()));
            return due.clamp(
                Duration::from_millis(1),
                Duration::from_millis(PUMP_PENDING_FRAME_CAP_MS),
            );
        }
        if self.decode_worker.is_some()
            || self.decoder_waiting_for_download.is_some()
            || self.should_poll_source()
        {
            return Duration::from_millis(PUMP_ACTIVE_INTERVAL_MS);
        }
        Duration::from_millis(PUMP_IDLE_INTERVAL_MS)
    }

    /// Installs the UI-thread pump task that drives `step_playback`. The task
    /// wakes on the pump's wake channel (media commands, picture-in-picture
    /// commands, projection watchers) and on the delay the previous tick
    /// computed, and exits when the renderer is dropped.
    fn install_pump(this: &Rc<RefCell<Self>>) {
        let wake = this
            .borrow_mut()
            .pump_wake_receiver
            .take()
            .expect("the pump's wake receiver is installed once");
        spawn_local(Self::pump_loop(Rc::downgrade(this), wake)).detach();
    }

    #[expect(
        clippy::future_not_send,
        reason = "the pump loop runs on the UI thread via spawn_local"
    )]
    async fn pump_loop(weak: Weak<RefCell<Self>>, wake: AsyncReceiver<()>) {
        loop {
            let delay = {
                let Some(this) = weak.upgrade() else {
                    break;
                };
                this.borrow().next_pump_delay()
            };
            futures::select_biased! {
                waked = wake.recv().fuse() => {
                    if waked.is_err() {
                        break;
                    }
                }
                () = futures_timer::Delay::new(delay).fuse() => {}
            }
            let Some(this) = weak.upgrade() else {
                break;
            };
            this.borrow_mut().step_playback();
            // Reported outside the renderer's borrow: a size change lays
            // the video out again, and measuring reads the renderer.
            let (size, dimensions) = {
                let renderer = this.borrow();
                (renderer.size.clone(), renderer.current_video_dimensions())
            };
            size.report(dimensions);
        }
    }

    fn update_color_profile(&mut self, profile: VideoColorInfo, source_label: &str) {
        if self.color_profile_initialized && self.color_profile == profile {
            return;
        }

        tracing::info!(
            "video GPU color profile source={} matrix={:?} primaries={:?} range={:?} transfer={:?} hdr={} wide_gamut={}",
            source_label,
            profile.matrix,
            profile.primaries,
            profile.range,
            profile.transfer,
            profile.is_hdr(),
            profile.is_wide_gamut(),
        );
        self.color_profile = profile;
        self.color_profile_initialized = true;
    }

    fn install_spherical_projection_watchers(&mut self) {
        let VideoProjection::Equirectangular(projection) = &self.projection else {
            return;
        };
        if !self.spherical_projection_watchers.is_empty() {
            return;
        }
        let viewport = projection.viewport();
        let redraw = self.pump_wake_redraw.clone();
        self.spherical_projection_watchers = [
            viewport.yaw_signal(),
            viewport.pitch_signal(),
            viewport.vertical_field_of_view_signal(),
        ]
        .into_iter()
        .map(|signal| {
            let redraw = redraw.clone();
            nami::Signal::watch(&signal, move |_| redraw.request_redraw())
        })
        .collect();
    }

    fn reconcile_source(&mut self) {
        let item = waterui_core::Signal::snapshot(&self.source_signal);
        assert!(
            !self.projection.is_spherical() || item.drm.is_none(),
            "spherical projection cannot sample a platform-protected video surface"
        );
        let source_unchanged = item.source == self.source;
        let delivery_unchanged = item.delivery == self.delivery;
        let sidecars_unchanged = item.subtitle_tracks == self.sidecar_subtitle_tracks;
        let drm_unchanged = item.drm == self.drm;
        if source_unchanged && delivery_unchanged && sidecars_unchanged && drm_unchanged {
            return;
        }

        self.stop_decode_worker();
        if let Some(player) = self.audio.player.take() {
            player.stop();
        }
        if let Some(mut poller) = self.media_command_poller.take() {
            poller.stop();
        }
        self.media_session = None;

        self.source = item.source;
        self.delivery = item.delivery;
        self.drm = item.drm;
        self.first_frame_ledger.reset_for_source(&self.source);
        self.sidecar_subtitle_tracks = item.subtitle_tracks;
        self.subtitle_tracks = self.sidecar_subtitle_tracks.clone();
        self.active_subtitle_track = None;
        self.pending_frame = None;
        self.presented_frame_history.clear();
        self.pending_frame_step = None;
        self.pending_forward_steps = 0;
        self.pending_backward_steps = 0;
        self.last_step_forward_generation = self.playback.step_forward_generation.snapshot();
        self.last_step_backward_generation = self.playback.step_backward_generation.snapshot();
        self.video_dimensions = None;
        self.duration = Duration::ZERO;
        self.live_window = None;
        self.live_playback_rate_range = None;
        self.live_catch_up_rate = NORMAL_PLAYBACK_RATE;
        self.source_path = None;
        self.source_asset = FileAssetState::Unresolved;
        self.subtitle_asset = None;
        self.source_flags = SourceFlags::default();
        self.subtitle_cues.clear();
        self.timed_metadata.clear();
        self.last_subtitle_text = None;
        self.download_generation = 0;
        self.decoder_waiting_for_download = None;
        self.downloaded_bytes = 0;
        self.download_total_bytes = None;
        self.last_reported_buffer_level_ms = None;
        self.observability.reset(
            self.playback_policy.network().initial_bandwidth(),
            Instant::now(),
        );
        self.playback_flags = PlaybackFlags::default();
        self.playback_anchor_pts = Duration::ZERO;
        self.playback_anchor_instant = None;
        self.control_flags.seek_inflight = false;
        self.pending_seek_request = None;
        self.last_handled_seek_generation = Some(self.playback.seek_generation.snapshot());
        self.last_reported_progress = 0.0;
        self.color_profile = VideoColorInfo::default();
        self.color_profile_initialized = false;
        self.presenter.reset();

        self.push_progress_update(0.0);
        self.push_ui_update(UiUpdate::Duration(0.0));
        self.push_position_update(0.0);
        self.push_ui_update(UiUpdate::LiveWindow(None));
        self.push_ui_update(UiUpdate::AudioTracks(Vec::new()));
        self.push_ui_update(UiUpdate::VideoTracks(Vec::new()));
        self.push_ui_update(UiUpdate::Subtitle(String::new()));
        self.push_ui_update(UiUpdate::SubtitleTracks(runtime_subtitle_track_info(
            &self.subtitle_tracks,
        )));
        self.pump_wake_redraw.request_redraw();
    }

    fn reconcile_audio_track_selection(&mut self) {
        let selection = self.audio_track_selection.snapshot();
        if selection == self.last_audio_track_selection {
            return;
        }
        self.last_audio_track_selection = selection;
        if self.decode_worker.is_none() {
            return;
        }

        let position = self.playback_position(Instant::now());
        if let Err(message) = self.restart_decoder_from_position(position) {
            self.fail_playback(message);
        }
    }

    fn reconcile_video_track_selection(&mut self) {
        let selection = self.video_track_selection.snapshot();
        if selection == self.last_video_track_selection {
            return;
        }
        self.last_video_track_selection = selection;
        if self.decode_worker.is_none() {
            return;
        }
        if matches!(self.delivery, Delivery::Progressive) {
            if let VideoTrackSelection::Track(index) = selection {
                self.emit_event(VideoEvent::Error {
                    message: format!(
                        "progressive playback has no adaptive video representation at index {index}"
                    ),
                });
            }
            return;
        }

        let position = self.playback_position(Instant::now());
        if let Err(message) = self.restart_decoder_from_position(position) {
            self.fail_playback(message);
        }
    }

    fn reconcile_subtitle_track_selection(&mut self) {
        let selection = self.subtitle_selection.snapshot();
        if selection == self.last_subtitle_selection {
            return;
        }

        let sidecar_track_count = self.sidecar_subtitle_tracks.len();
        let previous_segmented_selection =
            segmented_subtitle_track_selection(sidecar_track_count, self.last_subtitle_selection);
        let next_segmented_selection =
            segmented_subtitle_track_selection(sidecar_track_count, selection);
        self.last_subtitle_selection = selection;
        self.active_subtitle_track = None;
        self.subtitle_asset = None;
        self.subtitle_cues.clear();
        self.set_subtitle_text(None);

        if self.decode_worker.is_none()
            || matches!(self.delivery, Delivery::Progressive)
            || previous_segmented_selection == next_segmented_selection
        {
            return;
        }

        let position = self.playback_position(Instant::now());
        if let Err(message) = self.restart_decoder_from_position(position) {
            self.fail_playback(message);
        }
    }

    const fn should_poll_source(&self) -> bool {
        matches!(self.delivery, Delivery::Progressive)
            && matches!(
                self.source_asset,
                FileAssetState::Unresolved | FileAssetState::Downloading { .. }
            )
    }

    const fn is_source_downloading(&self) -> bool {
        matches!(self.delivery, Delivery::Progressive)
            && matches!(self.source_asset, FileAssetState::Downloading { .. })
    }

    fn poll_source_download_updates(&mut self) {
        if !self.is_source_downloading() {
            return;
        }

        if let Err(message) = self.resolve_source_path() {
            self.fail_source(message);
            return;
        }
        self.resume_decoder_after_download_progress();
    }

    fn resume_decoder_after_download_progress(&mut self) {
        let Some(waiting_generation) = self.decoder_waiting_for_download else {
            return;
        };
        if self.download_generation <= waiting_generation {
            return;
        }
        let now = Instant::now();
        if !self.is_realtime_policy()
            && self.estimated_buffered_ahead_ms(now) < self.playback_policy.vod_resume_buffer_ms()
        {
            return;
        }

        self.decoder_waiting_for_download = None;
        self.stop_decode_worker();
        let position = self.duration.mul_f64(self.last_reported_progress);
        if let Err(message) = self.restart_decoder_from_position(position) {
            self.stop_decode_worker();
            self.fail_playback(message);
        }
    }

    fn resolve_source_path(&mut self) -> Result<Option<PathBuf>, String> {
        if !matches!(self.delivery, Delivery::Progressive) {
            return Err(String::from(
                "segmented media must be opened by the HLS/DASH session, not the progressive asset resolver",
            ));
        }
        loop {
            match &mut self.source_asset {
                FileAssetState::Unresolved => {
                    if is_remote_url(&self.source) {
                        return Ok(self.begin_remote_source_download());
                    }

                    let local_path = local_source_path(&self.source);
                    self.source_asset = FileAssetState::Ready(local_path.clone());
                    self.downloaded_bytes = downloaded_len(&local_path);
                    self.download_total_bytes = Some(self.downloaded_bytes);
                    return Ok(Some(local_path));
                }
                FileAssetState::Downloading {
                    path,
                    receiver,
                    ready,
                } => match receiver.try_recv() {
                    Ok(DownloadUpdate::Progress {
                        bytes_written,
                        total_bytes,
                    }) => {
                        if bytes_written > self.downloaded_bytes {
                            self.download_generation = self.download_generation.wrapping_add(1);
                        }
                        self.downloaded_bytes = bytes_written;
                        self.download_total_bytes = total_bytes;
                        self.observability
                            .record_progressive_transfer(bytes_written, Instant::now());
                    }
                    Ok(DownloadUpdate::Ready) => {
                        tracing::info!("video download became playable: {}", path.display());
                        self.download_generation = self.download_generation.wrapping_add(1);
                        *ready = true;
                        return Ok(Some(path.clone()));
                    }
                    Ok(DownloadUpdate::Finished(committed_path)) => {
                        tracing::info!("video download finished: {}", committed_path.display());
                        // Retry audio open once the file is complete. Early attempts on
                        // partial downloads may fail when container metadata isn't ready.
                        self.download_generation = self.download_generation.wrapping_add(1);
                        self.downloaded_bytes = downloaded_len(&committed_path);
                        self.download_total_bytes = Some(self.downloaded_bytes);
                        if self.source_path.as_ref() == Some(path) {
                            self.source_path = Some(committed_path.clone());
                        }
                        let resolved = committed_path;
                        self.source_asset = FileAssetState::Ready(resolved.clone());
                        return Ok(Some(resolved));
                    }
                    Ok(DownloadUpdate::Failed(message)) => {
                        tracing::warn!("video download failed: {message}");
                        self.source_asset = FileAssetState::Failed(message.clone());
                        return Err(message);
                    }
                    Err(TryRecvError::Empty) => {
                        return if *ready {
                            Ok(Some(path.clone()))
                        } else {
                            Ok(None)
                        };
                    }
                    Err(TryRecvError::Disconnected) => {
                        let message = String::from(
                            "video download channel disconnected before atomic cache commit",
                        );
                        self.source_asset = FileAssetState::Failed(message.clone());
                        return Err(message);
                    }
                },
                FileAssetState::Ready(path) => return Ok(Some(path.clone())),
                FileAssetState::Failed(message) => return Err(message.clone()),
            }
        }
    }

    fn begin_remote_source_download(&mut self) -> Option<PathBuf> {
        let cache_path = cached_video_path(&self.source);
        if cache_path.exists() {
            tracing::info!("using cached video source: {}", cache_path.display());
            self.source_asset = FileAssetState::Ready(cache_path.clone());
            self.downloaded_bytes = downloaded_len(&cache_path);
            self.download_total_bytes = Some(self.downloaded_bytes);
            return Some(cache_path);
        }

        tracing::info!("starting video download: {}", self.source.as_str());
        self.downloaded_bytes = 0;
        self.download_total_bytes = None;
        self.observability
            .begin_progressive_transfer(Instant::now());
        let (path, receiver) = start_asset_download(self.source.as_str(), cache_path);
        self.source_asset = FileAssetState::Downloading {
            path,
            receiver,
            ready: false,
        };
        None
    }

    fn set_subtitle_text(&mut self, next: Option<String>) {
        if self.last_subtitle_text == next {
            return;
        }

        let update = next.clone().unwrap_or_default();
        self.last_subtitle_text = next;
        self.push_ui_update(UiUpdate::Subtitle(update));
    }

    fn ensure_embedded_subtitle_tracks(&mut self) -> Result<(), String> {
        if self.source_flags.embedded_subtitle_tracks == CompletionState::Complete {
            return Ok(());
        }
        if !matches!(self.delivery, Delivery::Progressive) {
            return Ok(());
        }
        if !self.playback_flags.ready_sent {
            return Ok(());
        }

        let source_path = if let Some(path) = self.source_path.clone() {
            path
        } else {
            match self.resolve_source_path()? {
                Some(path) => path,
                None => return Ok(()),
            }
        };

        let embedded_tracks =
            embedded_subtitle_tracks(&source_path).map_err(|error| error.to_string())?;
        if !embedded_tracks.is_empty() {
            self.subtitle_tracks
                .extend(runtime_embedded_subtitle_tracks(&embedded_tracks));
            self.push_ui_update(UiUpdate::SubtitleTracks(runtime_subtitle_track_info(
                &self.subtitle_tracks,
            )));
        }
        self.source_flags.embedded_subtitle_tracks = CompletionState::Complete;
        Ok(())
    }

    const fn subtitle_track_discovery_pending(&self) -> bool {
        match self.delivery {
            Delivery::Progressive => {
                matches!(
                    self.source_flags.embedded_subtitle_tracks,
                    CompletionState::Pending
                )
            }
            Delivery::Hls | Delivery::Dash => {
                matches!(
                    self.source_flags.manifest_subtitle_tracks,
                    CompletionState::Pending
                )
            }
        }
    }

    fn sync_selected_subtitle_track(&mut self) -> Result<(), String> {
        self.ensure_embedded_subtitle_tracks()?;
        let selection = self.subtitle_selection.snapshot();
        let next = match resolve_selected_subtitle_index(&self.subtitle_tracks, selection) {
            Ok(next) => next,
            Err(_)
                if self.subtitle_track_discovery_pending()
                    && matches!(selection, SubtitleSelection::Track(_)) =>
            {
                return Ok(());
            }
            Err(message) => return Err(message),
        };
        if self.active_subtitle_track == next {
            return Ok(());
        }

        self.active_subtitle_track = next;
        self.subtitle_asset = next.and_then(|index| {
            self.subtitle_tracks.get(index).and_then(|track| {
                matches!(track.source, RuntimeSubtitleSource::Sidecar(_))
                    .then_some(FileAssetState::Unresolved)
            })
        });
        self.source_flags.subtitle_error = ErrorReportState::Clear;
        self.subtitle_cues.clear();
        self.set_subtitle_text(None);
        Ok(())
    }

    fn active_subtitle_is_manifest(&self) -> bool {
        self.active_subtitle_track.is_some_and(|index| {
            self.subtitle_tracks
                .get(index)
                .is_some_and(|track| matches!(track.source, RuntimeSubtitleSource::Manifest(_)))
        })
    }

    fn replace_manifest_subtitle_tracks(&mut self, tracks: &[SelectableSubtitleTrack]) {
        let had_active_manifest = self.active_subtitle_is_manifest();
        self.subtitle_tracks
            .retain(|track| !matches!(track.source, RuntimeSubtitleSource::Manifest(_)));
        self.subtitle_tracks
            .extend(runtime_manifest_subtitle_tracks(tracks));
        self.source_flags.manifest_subtitle_tracks = CompletionState::Complete;
        if had_active_manifest {
            self.active_subtitle_track = None;
            self.subtitle_cues.clear();
            self.set_subtitle_text(None);
        }
        self.push_ui_update(UiUpdate::SubtitleTracks(runtime_subtitle_track_info(
            &self.subtitle_tracks,
        )));
    }

    fn append_manifest_subtitle_cues(&mut self, mut cues: Vec<SubtitleCue>) {
        if !self.active_subtitle_is_manifest() {
            return;
        }
        self.subtitle_cues.append(&mut cues);
        self.subtitle_cues.sort_by_key(|cue| (cue.start, cue.end));
        self.subtitle_cues.dedup_by(|later, earlier| {
            later.start == earlier.start && later.end == earlier.end && later.text == earlier.text
        });
    }

    fn ensure_subtitle_cues(&mut self) -> Result<(), String> {
        self.sync_selected_subtitle_track()?;

        let Some(track_index) = self.active_subtitle_track else {
            self.set_subtitle_text(None);
            return Ok(());
        };
        let track = self
            .subtitle_tracks
            .get(track_index)
            .ok_or_else(|| {
                format!(
                    "active subtitle track index {track_index} is out of range for {} tracks",
                    self.subtitle_tracks.len()
                )
            })?
            .clone();
        if !self.subtitle_cues.is_empty() {
            return Ok(());
        }

        match track.source {
            RuntimeSubtitleSource::Embedded(track) => self.load_embedded_subtitle_cues(&track),
            RuntimeSubtitleSource::Sidecar(track) => self.load_sidecar_subtitle_cues(&track),
            RuntimeSubtitleSource::Manifest(_) => Ok(()),
        }
    }

    fn load_embedded_subtitle_cues(
        &mut self,
        track: &EmbeddedSubtitleSourceTrack,
    ) -> Result<(), String> {
        let source_path = if let Some(path) = self.source_path.clone() {
            path
        } else {
            match self.resolve_source_path()? {
                Some(path) => path,
                None => return Ok(()),
            }
        };
        self.subtitle_cues = read_embedded_subtitle_cues(&source_path, track.track_id)
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|cue| SubtitleCue {
                start: cue.start,
                end: cue.end,
                text: cue.text,
            })
            .collect();
        Ok(())
    }

    fn load_sidecar_subtitle_cues(&mut self, track: &SubtitleTrack) -> Result<(), String> {
        let subtitle_source = track.source();
        let Some(asset) = self.subtitle_asset.as_mut() else {
            return Ok(());
        };

        loop {
            match asset {
                FileAssetState::Unresolved => {
                    if is_remote_url(subtitle_source) {
                        let cache_path = cached_subtitle_path(subtitle_source);
                        if cache_path.exists() {
                            self.subtitle_cues = parse_subtitles_from_path(&cache_path)
                                .map_err(|error| error.to_string())?;
                            *asset = FileAssetState::Ready(cache_path);
                            return Ok(());
                        }

                        let (path, receiver) =
                            start_asset_download(subtitle_source.as_str(), cache_path);
                        *asset = FileAssetState::Downloading {
                            path,
                            receiver,
                            ready: false,
                        };
                        return Ok(());
                    }

                    let local_path = local_source_path(subtitle_source);
                    self.subtitle_cues = parse_subtitles_from_path(&local_path)
                        .map_err(|error| error.to_string())?;
                    *asset = FileAssetState::Ready(local_path);
                    return Ok(());
                }
                FileAssetState::Downloading { receiver, .. } => match receiver.try_recv() {
                    Ok(DownloadUpdate::Progress { .. } | DownloadUpdate::Ready) => {}
                    Ok(DownloadUpdate::Finished(committed_path)) => {
                        self.subtitle_cues = parse_subtitles_from_path(&committed_path)
                            .map_err(|error| error.to_string())?;
                        *asset = FileAssetState::Ready(committed_path);
                        return Ok(());
                    }
                    Err(TryRecvError::Disconnected) => {
                        let message =
                            String::from("subtitle download channel disconnected before commit");
                        *asset = FileAssetState::Failed(message.clone());
                        return Err(message);
                    }
                    Ok(DownloadUpdate::Failed(message)) => {
                        let message = format!("subtitle download failed: {message}");
                        *asset = FileAssetState::Failed(message.clone());
                        return Err(message);
                    }
                    Err(TryRecvError::Empty) => return Ok(()),
                },
                FileAssetState::Ready(_) => return Ok(()),
                FileAssetState::Failed(message) => return Err(message.clone()),
            }
        }
    }

    fn sync_subtitle_text(&mut self, now: Instant) {
        let position = self.playback_position(now);
        if self.active_subtitle_is_manifest() {
            let expired = self
                .subtitle_cues
                .partition_point(|cue| cue.end <= position);
            self.subtitle_cues.drain(..expired);
        }
        let next = active_subtitle_text(&self.subtitle_cues, position)
            .map(ToOwned::to_owned)
            .filter(|text| !text.trim().is_empty());
        self.set_subtitle_text(next);
    }

    fn append_timed_metadata(&mut self, metadata: Vec<EngineTimedMetadata>) {
        merge_timed_metadata(&mut self.timed_metadata, metadata);
    }

    fn sync_timed_metadata(&mut self, now: Instant) {
        let position = self.playback_position(now);
        let events = take_due_timed_metadata(&mut self.timed_metadata, position);
        for event in events {
            self.emit_event(VideoEvent::TimedMetadata {
                metadata: TimedMetadata::new(
                    event.scheme_id_uri(),
                    event.value(),
                    event.id(),
                    event.presentation_time(),
                    event.duration(),
                    event.message_data().to_vec(),
                ),
            });
        }
    }

    fn stop_decode_worker(&mut self) {
        if let Some(mut worker) = self.decode_worker.take() {
            worker.stop();
        }
        #[cfg(target_os = "android")]
        {
            self.pending_protected_frame = None;
        }
    }

    fn start_decode_worker(&mut self, source_path: &Path, start_progress: f64) {
        tracing::info!(
            "start video decoder worker source={} progress={start_progress:.3}",
            source_path.display()
        );
        self.stop_decode_worker();
        if let Err(message) = self.validate_self_drawn_power_policy() {
            self.handle_decoder_error(message);
            return;
        }
        let config = ProgressiveDecoderConfig::new(
            self.audio_output.clone(),
            self.audio_track_selection.snapshot(),
            self.playback_policy.network().maximum_prefetch_buffer(),
        );
        #[cfg(target_os = "android")]
        let config = config.android_playback(self.android_playback_config());
        self.decode_worker = Some(DecoderWorker::spawn_progressive(
            source_path.to_path_buf(),
            config,
            start_progress,
        ));
        self.source_path = Some(source_path.to_path_buf());
        self.prepare_decode_worker();
    }

    fn start_segmented_decode_worker(
        &mut self,
        protocol: SegmentedProtocol,
        viewport: Option<(u32, u32)>,
        start_progress: f64,
    ) {
        tracing::info!(
            "start segmented video decoder source={} protocol={protocol:?} progress={start_progress:.3}",
            self.source.as_str()
        );
        self.stop_decode_worker();
        if let Err(message) = self.validate_self_drawn_power_policy() {
            self.handle_decoder_error(message);
            return;
        }
        if let Some(audio) = self.audio.player.take() {
            audio.stop();
        }
        if self.active_subtitle_is_manifest() {
            self.subtitle_cues.clear();
            self.set_subtitle_text(None);
        }
        let config = SegmentedDecoderConfig::new(
            self.playback_policy.network(),
            viewport,
            self.audio_output.clone(),
            self.last_audio_track_selection,
            self.last_video_track_selection,
            segmented_subtitle_track_selection(
                self.sidecar_subtitle_tracks.len(),
                self.last_subtitle_selection,
            ),
        );
        #[cfg(target_os = "android")]
        let config = config.android_playback(self.android_playback_config());
        self.decode_worker = Some(DecoderWorker::spawn_segmented(
            self.source.as_str().to_owned(),
            protocol,
            config,
            start_progress,
        ));
        self.source_path = None;
        self.prepare_decode_worker();
    }

    fn validate_self_drawn_power_policy(&self) -> Result<(), String> {
        if cfg!(target_os = "android")
            || self.playback_policy.get_power() == PlaybackPowerPolicy::PlatformManaged
        {
            return Ok(());
        }
        Err(format!(
            "required {:?} playback is unavailable on the self-drawn {} backend",
            self.playback_policy.get_power(),
            std::env::consts::OS
        ))
    }

    #[cfg(target_os = "android")]
    fn android_playback_config(&self) -> AndroidPlaybackConfig {
        let clock = if self.playback_policy.realtime() {
            AndroidPlaybackClock::Realtime
        } else {
            AndroidPlaybackClock::Fixed(self.playback_rate.snapshot())
        };
        let video_access = if self.projection.is_spherical() {
            AndroidVideoAccess::GpuSamplingRequired
        } else {
            AndroidVideoAccess::DirectSurface
        };
        let audio_processing = if self.skip_silence.snapshot() {
            AndroidAudioProcessing::SkipSilence
        } else {
            AndroidAudioProcessing::DirectCompressedEligible
        };
        let audio_route = if self.audio_output.selected_device().is_some() {
            AndroidAudioRoute::ExplicitDevice
        } else {
            AndroidAudioRoute::PlatformSelected
        };
        AndroidPlaybackConfig::new(
            self.drm.clone(),
            self.license_server.clone(),
            self.video_surface_receiver.clone(),
            self.playback_policy.get_power(),
            AndroidPowerCompatibility::new(clock, video_access, audio_processing, audio_route),
        )
    }

    fn prepare_decode_worker(&mut self) {
        self.playback_output_path = PlaybackOutputPath::DecodedPcmGpu;
        self.pending_frame = None;
        self.timed_metadata.clear();
        #[cfg(target_os = "android")]
        {
            self.pending_protected_frame = None;
        }
        self.playback_flags.first_frame_presented = false;
        self.playback_flags.ended_sent = false;
        self.playback_flags.decoder_lifecycle = DecoderLifecycle::Active;
        self.last_handled_seek_generation = Some(self.playback.seek_generation.snapshot());
        self.pending_seek_request = None;
        self.control_flags.seek_inflight = false;
        self.last_seek_restart_at = None;
        self.decoder_waiting_for_download = None;
        self.last_reported_buffer_level_ms = None;
        self.set_buffering(true);
    }

    fn restart_decoder_from_position(&mut self, position: Duration) -> Result<(), String> {
        match self.delivery {
            Delivery::Hls => {
                self.start_segmented_decode_worker(
                    SegmentedProtocol::Hls,
                    self.viewport.get(),
                    0.0,
                );
                if !position.is_zero()
                    && let Some(worker) = self.decode_worker.as_ref()
                {
                    worker.request_seek(position);
                }
                return Ok(());
            }
            Delivery::Dash => {
                self.start_segmented_decode_worker(
                    SegmentedProtocol::Dash,
                    self.viewport.get(),
                    0.0,
                );
                if !position.is_zero()
                    && let Some(worker) = self.decode_worker.as_ref()
                {
                    worker.request_seek(position);
                }
                return Ok(());
            }
            Delivery::Progressive => {}
        }
        let source_path = if let Some(path) = self.source_path.clone() {
            path
        } else {
            match self.resolve_source_path()? {
                Some(path) => path,
                None => return Ok(()),
            }
        };

        self.start_decode_worker(&source_path, progress_for_position(self.duration, position));
        Ok(())
    }

    fn open_decode_state(&mut self, viewport: Option<(u32, u32)>) {
        let restart_from_beginning =
            self.playback_flags.ended_sent && self.last_reported_progress >= 0.999;
        let start_progress = if restart_from_beginning {
            0.0
        } else {
            self.last_reported_progress.clamp(0.0, 1.0)
        };
        if restart_from_beginning {
            self.last_reported_progress = 0.0;
            self.playback_anchor_pts = Duration::ZERO;
            self.playback_anchor_instant = None;
            self.playback_flags.ended_sent = false;
        }

        match self.delivery {
            Delivery::Hls => {
                self.start_segmented_decode_worker(
                    SegmentedProtocol::Hls,
                    viewport,
                    start_progress,
                );
                self.source_flags.source_error = ErrorReportState::Clear;
                return;
            }
            Delivery::Dash => {
                self.start_segmented_decode_worker(
                    SegmentedProtocol::Dash,
                    viewport,
                    start_progress,
                );
                self.source_flags.source_error = ErrorReportState::Clear;
                return;
            }
            Delivery::Progressive => {}
        }

        let source_path = match self.resolve_source_path() {
            Ok(Some(path)) => path,
            Ok(None) => {
                self.set_buffering(true);
                return;
            }
            Err(message) => {
                self.fail_source(message);
                return;
            }
        };

        self.start_decode_worker(&source_path, start_progress);
        self.source_flags.source_error = ErrorReportState::Clear;
    }

    fn reconcile_play_request_from_ui(&mut self) {
        let ui_playing = self.playback.desired_playing.snapshot();
        let user_initiated_change = self.pending_play_request_sync.is_none()
            && ui_playing != self.control_flags.play_requested;
        if let Some(pending) = self.pending_play_request_sync {
            if ui_playing == pending {
                self.pending_play_request_sync = None;
            } else {
                return;
            }
        }

        if user_initiated_change {
            self.audio.flags.resume_after_focus_gain = false;
            self.set_audio_focus_ducked(false);
        }

        self.update_play_requested(ui_playing);
    }

    fn set_play_requested(&mut self, playing: bool) {
        self.update_play_requested(playing);
        self.pending_play_request_sync = Some(playing);
        self.push_ui_update(UiUpdate::Playing(playing));
    }

    fn update_play_requested(&mut self, playing: bool) {
        if self.control_flags.play_requested == playing {
            return;
        }
        if playing && self.playback_flags.decoder_lifecycle == DecoderLifecycle::Failed {
            self.playback_flags.decoder_lifecycle = DecoderLifecycle::Active;
            self.source_flags.source_error = ErrorReportState::Clear;
        }
        self.control_flags.play_requested = playing;
        self.emit_event(VideoEvent::PlaybackStateChanged { playing });
    }

    fn set_audio_focus_ducked(&mut self, ducked: bool) {
        if self.audio.flags.focus_ducked == ducked {
            return;
        }

        self.audio.flags.focus_ducked = ducked;
        self.audio.last_applied_volume = None;
        self.sync_audio_volume();
    }

    fn queue_seek_request(&mut self, position: Duration, sync_player: bool) {
        let requested = self.clamp_seek_position(position);
        self.pending_seek_request = Some(requested);
        if sync_player {
            self.push_ui_update(UiUpdate::SeekRequest(requested));
        }
    }

    fn clamp_seek_position(&self, position: Duration) -> Duration {
        self.playback.live_window.snapshot().map_or_else(
            || position.min(self.duration),
            |window| position.clamp(window.seekable_start(), window.seekable_end()),
        )
    }

    fn timeline_progress(&self, position: Duration) -> f64 {
        self.playback.live_window.snapshot().map_or_else(
            || progress_for_position(self.duration, position),
            |window| {
                progress_for_position(
                    window
                        .seekable_end()
                        .saturating_sub(window.seekable_start()),
                    position.saturating_sub(window.seekable_start()),
                )
            },
        )
    }

    fn queue_navigation_controls(&self) -> QueueNavigationControls {
        QueueNavigationControls::disabled()
            .with_next_enabled(self.has_next.snapshot())
            .with_previous_enabled(self.has_previous.snapshot())
    }

    fn handle_media_command(&mut self, command: &MediaCommand) {
        let now = Instant::now();
        match command {
            MediaCommand::Play => {
                self.audio.flags.resume_after_focus_gain = false;
                self.set_audio_focus_ducked(false);
                self.set_play_requested(true);
            }
            MediaCommand::Pause
            | MediaCommand::AudioFocusLost
            | MediaCommand::AudioBecomingNoisy => {
                self.audio.flags.resume_after_focus_gain = false;
                self.set_audio_focus_ducked(false);
                self.set_play_requested(false);
            }
            MediaCommand::PlayPause => {
                self.audio.flags.resume_after_focus_gain = false;
                self.set_audio_focus_ducked(false);
                self.set_play_requested(!self.control_flags.play_requested);
            }
            MediaCommand::Stop => {
                self.audio.flags.resume_after_focus_gain = false;
                self.set_audio_focus_ducked(false);
                self.set_play_requested(false);
                let start = self
                    .playback
                    .live_window
                    .snapshot()
                    .map_or(Duration::ZERO, LiveWindow::seekable_start);
                self.queue_seek_request(start, true);
            }
            MediaCommand::Seek(position) => {
                self.queue_seek_request(*position, true);
            }
            MediaCommand::SeekForward(delta) => {
                let target = self.playback_position(now).saturating_add(*delta);
                self.queue_seek_request(target, true);
            }
            MediaCommand::SeekBackward(delta) => {
                let target = self.playback_position(now).saturating_sub(*delta);
                self.queue_seek_request(target, true);
            }
            MediaCommand::AudioFocusGained => {
                self.set_audio_focus_ducked(false);
                if self.audio.flags.resume_after_focus_gain {
                    self.audio.flags.resume_after_focus_gain = false;
                    self.set_play_requested(true);
                }
            }
            MediaCommand::AudioFocusLostTransient => {
                self.audio.flags.resume_after_focus_gain = self.control_flags.play_requested;
                self.set_audio_focus_ducked(false);
                self.set_play_requested(false);
            }
            MediaCommand::AudioFocusLostDuck => {
                self.audio.flags.resume_after_focus_gain = false;
                self.set_audio_focus_ducked(true);
            }
            MediaCommand::Next => {
                self.controller
                    .next()
                    .expect("enabled next media command must resolve a playlist item");
                self.emit_event(VideoEvent::NextRequested);
            }
            MediaCommand::Previous => {
                self.controller
                    .previous()
                    .expect("enabled previous media command must resolve a playlist item");
                self.emit_event(VideoEvent::PreviousRequested);
            }
            _ => {
                tracing::warn!("ignoring unsupported video media command {command:?}");
            }
        }
    }

    fn poll_media_commands(&mut self) {
        loop {
            let command = self
                .media_command_poller
                .as_ref()
                .and_then(RedrawCommandPoller::poll_command);
            let Some(command) = command else {
                break;
            };
            self.handle_media_command(&command);
        }
    }

    fn poll_picture_in_picture_commands(&mut self) {
        loop {
            let command = self
                .picture_in_picture_commands
                .poller
                .as_ref()
                .and_then(RedrawCommandPoller::poll_command);
            let Some(command) = command else {
                break;
            };

            match command {
                PictureInPictureCommand::Play => self.handle_media_command(&MediaCommand::Play),
                PictureInPictureCommand::Pause => self.handle_media_command(&MediaCommand::Pause),
                PictureInPictureCommand::SeekForward(delta) => {
                    self.handle_media_command(&MediaCommand::SeekForward(delta));
                }
                PictureInPictureCommand::SeekBackward(delta) => {
                    self.handle_media_command(&MediaCommand::SeekBackward(delta));
                }
                PictureInPictureCommand::ActiveChanged(active) => {
                    self.emit_picture_in_picture_changed(active);
                }
            }
        }
    }

    fn should_open_decode_worker(&self) -> bool {
        self.can_present()
            && self.playback_flags.decoder_lifecycle != DecoderLifecycle::Failed
            && (self.source_path.is_none()
                || self.control_flags.play_requested
                || self.pending_seek_request.is_some())
    }

    const fn should_play(&self) -> bool {
        self.control_flags.play_requested
    }

    fn requested_playback_rate(&self) -> f32 {
        clamp_playback_rate(self.playback_rate.snapshot() * self.live_catch_up_rate)
    }

    fn sync_live_catch_up_rate(&mut self, should_play: bool, now: Instant) {
        let user_rate = clamp_playback_rate(self.playback_rate.snapshot());
        if !should_play
            || !self.playback_policy.realtime()
            || (user_rate - NORMAL_PLAYBACK_RATE).abs() > 0.001
        {
            self.live_catch_up_rate = NORMAL_PLAYBACK_RATE;
            return;
        }
        let Some(window) = self.live_window else {
            self.live_catch_up_rate = NORMAL_PLAYBACK_RATE;
            return;
        };
        let network = self.playback_policy.network();
        let mut minimum = network.live_minimum_playback_rate();
        let mut maximum = network.live_maximum_playback_rate();
        if let Some(manifest) = self.live_playback_rate_range {
            minimum = minimum.max(manifest.minimum());
            maximum = maximum.min(manifest.maximum());
        }
        self.live_catch_up_rate = select_live_catch_up_rate(
            self.live_catch_up_rate,
            self.playback_position(now),
            window.target_position(),
            network.live_catch_up_tolerance(),
            minimum,
            maximum,
        );
    }

    fn requested_preserve_pitch(&self) -> bool {
        self.preserve_pitch.snapshot()
    }

    const fn is_realtime_policy(&self) -> bool {
        self.playback_policy.realtime()
    }

    fn live_drop_threshold(&self) -> Duration {
        Duration::from_millis(u64::from(
            self.playback_policy.live_max_video_late_ms().max(1),
        ))
    }

    fn estimated_buffered_ahead(&self, now: Instant) -> Duration {
        if let Some(buffered) = self
            .audio
            .player
            .as_ref()
            .map(PlaybackAudio::buffered_duration)
        {
            return buffered;
        }
        let playback = self.playback_position(now);
        if self.duration.is_zero() {
            return Duration::ZERO;
        }

        if self.is_source_downloading() {
            let downloaded_ahead =
                self.download_total_bytes
                    .filter(|total| *total > 0)
                    .map(|total| {
                        let ratio = (usize_to_f64(self.downloaded_bytes, "downloaded byte count")
                            / usize_to_f64(total, "total byte count"))
                        .clamp(0.0, 1.0);
                        self.duration.mul_f64(ratio).saturating_sub(playback)
                    });
            if let Some(buffered) = downloaded_ahead {
                return buffered;
            }
        }

        if let Some(frame) = self.pending_frame.as_ref() {
            return frame.timing().presentation_time().saturating_sub(playback);
        }
        #[cfg(target_os = "android")]
        if let Some(frame) = self.pending_protected_frame {
            return frame.presentation_time.saturating_sub(playback);
        }

        if matches!(self.source_asset, FileAssetState::Ready(_)) {
            return self.duration.saturating_sub(playback);
        }

        Duration::ZERO
    }

    fn estimated_buffered_ahead_ms(&self, now: Instant) -> u32 {
        self.estimated_buffered_ahead(now)
            .as_millis()
            .min(u128::from(u32::MAX))
            .try_into()
            .expect("buffered milliseconds are clamped to u32")
    }

    fn maybe_emit_buffer_level(&mut self, now: Instant) {
        let buffered_ms = self.estimated_buffered_ahead_ms(now);
        let should_emit = self
            .last_reported_buffer_level_ms
            .is_none_or(|last| last.abs_diff(buffered_ms) >= BUFFER_LEVEL_REPORT_STEP_MS);
        if !should_emit {
            return;
        }

        self.last_reported_buffer_level_ms = Some(buffered_ms);
        self.emit_event(VideoEvent::BufferLevel { buffered_ms });
    }

    fn video_timeline_position(&self, now: Instant) -> Duration {
        self.playback_anchor_instant
            .map_or(self.playback_anchor_pts, |anchor| {
                self.playback_anchor_pts.saturating_add(
                    now.saturating_duration_since(anchor)
                        .mul_f64(f64::from(self.last_playback_rate)),
                )
            })
    }

    fn av_drift_ms(&self, now: Instant) -> Option<f32> {
        let audio = self.audio.player.as_ref()?;
        let audio_position = audio.position();
        let video_position = self.video_timeline_position(now);
        let delta = audio_position.as_secs_f64() - video_position.as_secs_f64();
        Some(f64_to_f32(delta * 1000.0, "audio-video drift milliseconds"))
    }

    fn maybe_emit_playback_metrics(&mut self, now: Instant) {
        if !self.observability.should_report(now) {
            return;
        }
        let metrics = self.observability.snapshot(
            now,
            self.playback_position(now),
            self.estimated_buffered_ahead(now),
            self.av_drift_ms(now),
        );
        self.observability.last_report_at = Some(now);
        self.emit_event(VideoEvent::PlaybackMetrics { metrics });
    }

    fn should_wait_for_vod_buffer(&self, now: Instant) -> bool {
        should_wait_for_vod_buffering(
            self.playback_policy,
            self.is_source_downloading(),
            self.download_total_bytes.is_some(),
            self.playback_flags.first_frame_presented,
            self.estimated_buffered_ahead_ms(now),
        )
    }

    fn should_enter_vod_stall_buffering(&self, now: Instant) -> bool {
        should_enter_vod_stall_buffering(
            self.playback_policy,
            self.is_source_downloading(),
            self.download_total_bytes.is_some(),
            self.playback_flags.first_frame_presented,
            self.estimated_buffered_ahead_ms(now),
        )
    }

    fn playback_position(&self, now: Instant) -> Duration {
        let audio_position = self
            .last_playing_state
            .then(|| self.audio.player.as_ref().map(PlaybackAudio::position))
            .flatten();
        let anchor_elapsed = self
            .playback_anchor_instant
            .map(|anchor| now.saturating_duration_since(anchor));
        playback_clock_position(
            audio_position,
            self.playback_anchor_pts,
            anchor_elapsed,
            self.last_playback_rate,
        )
    }

    fn set_playback_position(&mut self, pts: Duration, should_play: bool) {
        self.playback_anchor_pts = pts;
        self.playback_anchor_instant = should_play.then(Instant::now);
        self.last_playing_state = should_play;
        if self.player.is_some() {
            self.push_position_update(pts.as_secs_f64());
        }
    }

    fn update_playing_state(&mut self, should_play: bool) {
        if self.last_playing_state == should_play {
            return;
        }

        if should_play {
            self.playback_anchor_instant = Some(Instant::now());
        } else {
            self.playback_anchor_pts = self.playback_position(Instant::now());
            self.playback_anchor_instant = None;
        }
        self.last_playing_state = should_play;
        self.sync_audio_playback_params();
        self.sync_audio_playback(should_play);
        self.sync_picture_in_picture_controller(should_play);
    }

    fn sync_playback_rate(&mut self, should_play: bool) {
        let requested_rate = self.requested_playback_rate();
        if (requested_rate - self.last_playback_rate).abs() <= 0.001 {
            return;
        }

        let now = Instant::now();
        let current_pts = self.playback_position(now);
        self.playback_anchor_pts = current_pts;
        self.playback_anchor_instant = should_play.then_some(now);
        self.last_playback_rate = requested_rate;
        self.sync_audio_playback_params();
        self.sync_media_session(should_play);
    }

    fn sync_media_session(&mut self, should_play: bool) {
        let position = self.playback_position(Instant::now());
        let hold_audio_focus = should_play || self.audio.flags.resume_after_focus_gain;
        let queue_navigation_controls = self.queue_navigation_controls();
        if let Some(session) = self.media_session.as_mut() {
            session.sync(
                should_play,
                hold_audio_focus,
                position,
                self.last_playback_rate,
                queue_navigation_controls,
            );
        }
    }

    fn emit_event(&self, event: VideoEvent) {
        self.push_ui_update(UiUpdate::Event(event));
    }

    fn set_buffering(&mut self, buffering: bool) {
        if self.apply_buffering(buffering) {
            self.emit_event(if buffering {
                VideoEvent::Buffering
            } else {
                VideoEvent::BufferingEnded
            });
            self.maybe_emit_buffer_level(Instant::now());
        }
    }

    /// The single exit for every unrecoverable playback failure: reports the
    /// error and clears the buffering state without announcing
    /// `BufferingEnded`, which would tell observers playback can continue.
    /// `VideoEvent::Error` stays the last event so the phase remains `Failed`.
    fn fail_playback(&mut self, message: String) {
        self.apply_buffering(false);
        self.first_frame_ledger.fail(message.clone());
        self.emit_event(VideoEvent::Error { message });
    }

    /// Reports a source failure once per source; the buffering state clears on
    /// every report.
    fn fail_source(&mut self, message: String) {
        if self.source_flags.source_error == ErrorReportState::Clear {
            self.source_flags.source_error = ErrorReportState::Reported;
            self.fail_playback(message);
        } else {
            self.apply_buffering(false);
        }
    }

    /// Updates the buffering state and its observers; returns whether it changed.
    fn apply_buffering(&mut self, buffering: bool) -> bool {
        if self.control_flags.is_buffering == buffering {
            return false;
        }

        let now = Instant::now();
        let count_as_rebuffer = self.playback_flags.first_frame_presented
            && self.should_play()
            && !self.control_flags.seek_inflight;
        self.observability
            .record_buffering(buffering, count_as_rebuffer, now);
        self.control_flags.is_buffering = buffering;
        if self.player.is_some() {
            self.push_ui_update(UiUpdate::Buffering(buffering));
        }
        true
    }

    fn sync_audio_volume(&mut self) {
        let Some(audio) = self.audio.player.as_ref() else {
            return;
        };

        let volume = effective_audio_volume(
            self.volume.snapshot(),
            self.muted.snapshot(),
            self.audio.flags.focus_ducked,
        );

        if self
            .audio
            .last_applied_volume
            .is_some_and(|last| (last - volume).abs() <= 0.01)
        {
            return;
        }

        if let Err(error) = audio.set_volume(volume) {
            self.handle_decoder_error(format!("failed to set playback audio volume: {error}"));
            return;
        }
        self.audio.last_applied_volume = Some(volume);
    }

    fn sync_audio_playback_params(&mut self) {
        let Some(audio) = self.audio.player.as_ref() else {
            return;
        };

        let rate = self.requested_playback_rate();
        let preserve_pitch = self.requested_preserve_pitch();
        let streaming_rate_change = self
            .audio
            .last_applied_playback_rate
            .is_some_and(|last| (last - rate).abs() > 0.001)
            || self
                .audio
                .last_applied_preserve_pitch
                .is_some_and(|last| last != preserve_pitch);
        let rate_changed = self
            .audio
            .last_applied_playback_rate
            .is_none_or(|last| (last - rate).abs() > 0.001);
        let preserve_pitch_changed = self
            .audio
            .last_applied_preserve_pitch
            .is_none_or(|last| last != preserve_pitch);
        if !rate_changed && !preserve_pitch_changed {
            return;
        }

        if let Err(error) = audio.set_playback_rate(rate) {
            self.handle_decoder_error(format!("failed to set playback audio rate: {error}"));
            return;
        }
        if let Err(error) = audio.set_preserve_pitch(preserve_pitch) {
            self.handle_decoder_error(format!(
                "failed to set playback audio pitch policy: {error}"
            ));
            return;
        }

        self.audio.last_applied_playback_rate = Some(rate);
        self.audio.last_applied_preserve_pitch = Some(preserve_pitch);
        if streaming_rate_change {
            self.queue_seek_request(self.playback_position(Instant::now()), false);
        }
    }

    fn sync_audio_skip_silence(&mut self) {
        let enabled = self.skip_silence.snapshot();
        let Some(audio) = self.audio.player.as_ref() else {
            return;
        };
        if self.audio.last_applied_skip_silence == Some(enabled) {
            return;
        }
        if let Err(error) = audio.set_skip_silence(enabled) {
            self.handle_decoder_error(format!(
                "failed to set playback audio skip-silence policy: {error}"
            ));
            return;
        }
        self.audio.last_applied_skip_silence = Some(enabled);
    }

    fn sync_audio_playback(&mut self, should_play: bool) {
        let Some(audio) = self.audio.player.as_ref() else {
            return;
        };

        let result = if should_play {
            audio.play()
        } else {
            audio.pause()
        };
        if let Err(error) = result {
            self.handle_decoder_error(format!("failed to update playback audio state: {error}"));
        }
    }

    fn pause_audio_for_seek(&mut self) {
        let Some(audio) = self.audio.player.as_ref() else {
            return;
        };
        if let Err(error) = audio.pause() {
            self.handle_decoder_error(format!("failed to pause playback audio for seek: {error}"));
        }
    }

    fn drain_decoder_outputs(&mut self, should_play: bool) {
        if self.playback_flags.decoder_lifecycle == DecoderLifecycle::Exhausted {
            return;
        }
        loop {
            if !self.drop_late_pending_frame_if_needed(should_play) {
                break;
            }

            let Some(output) = self.next_decoder_output() else {
                break;
            };

            match self.handle_decoder_output(output, should_play) {
                DecoderDrain::Continue => {}
                DecoderDrain::Break => break,
                DecoderDrain::Return => return,
            }
        }
    }

    fn drop_late_pending_frame_if_needed(&mut self, should_play: bool) -> bool {
        let Some(presentation_time) = self.pending_video_presentation_time() else {
            return true;
        };
        let late_by = self
            .playback_position(Instant::now())
            .saturating_sub(presentation_time);
        let late_frame_threshold = if self.is_realtime_policy() {
            self.live_drop_threshold()
        } else {
            VOD_FRAME_DROP_THRESHOLD
        };
        if !should_play || late_by <= late_frame_threshold {
            return false;
        }

        tracing::warn!(
            "dropping stale video frame late_by_ms={} progress={:.3}",
            late_by.as_millis(),
            self.last_reported_progress
        );
        self.observability.record_dropped_video_frame();
        self.pending_frame = None;
        #[cfg(target_os = "android")]
        if let Some(frame) = self.pending_protected_frame.take()
            && let Some(worker) = self.decode_worker.as_ref()
        {
            worker.discard_protected(frame.sequence);
        }
        true
    }

    fn pending_video_presentation_time(&self) -> Option<Duration> {
        let clear = self
            .pending_frame
            .as_ref()
            .map(|frame| frame.timing().presentation_time());
        #[cfg(target_os = "android")]
        {
            clear.or_else(|| {
                self.pending_protected_frame
                    .map(|frame| frame.presentation_time)
            })
        }
        #[cfg(not(target_os = "android"))]
        clear
    }

    fn next_decoder_output(&mut self) -> Option<DecoderOutput> {
        if self.decoder_waiting_for_download.is_some() {
            return None;
        }
        let worker = self.decode_worker.as_mut()?;
        match worker.try_recv() {
            Ok(output) => Some(output),
            Err(async_channel::TryRecvError::Empty) => None,
            Err(async_channel::TryRecvError::Closed) => Some(DecoderOutput::Error(String::from(
                "Decoder worker disconnected",
            ))),
        }
    }

    fn handle_decoder_output(&mut self, output: DecoderOutput, should_play: bool) -> DecoderDrain {
        match output {
            DecoderOutput::Opened {
                duration,
                has_audio,
                video_dimensions,
                color_info,
            } => self.handle_decoder_opened(
                duration,
                has_audio,
                video_dimensions,
                color_info,
                should_play,
            ),
            DecoderOutput::SeekCompleted { pts } => {
                self.handle_decoder_seek_completed(pts, should_play);
                DecoderDrain::Continue
            }
            DecoderOutput::LiveWindow {
                window,
                playback_rate_range,
            } => self.handle_live_window_output(window, playback_rate_range),
            DecoderOutput::Frame(decoded) => self.handle_decoder_frame(decoded),
            #[cfg(target_os = "android")]
            DecoderOutput::ProtectedFrame {
                sequence,
                presentation_time,
            } => {
                if self.control_flags.seek_inflight {
                    if let Some(worker) = self.decode_worker.as_ref() {
                        worker.discard_protected(sequence);
                    }
                    DecoderDrain::Continue
                } else {
                    self.pending_protected_frame = Some(ProtectedPendingFrame {
                        sequence,
                        presentation_time,
                    });
                    self.playback_flags.ended_sent = false;
                    DecoderDrain::Break
                }
            }
            DecoderOutput::AudioTracks(tracks) => {
                self.push_ui_update(UiUpdate::AudioTracks(selectable_audio_track_info(&tracks)));
                DecoderDrain::Continue
            }
            DecoderOutput::VideoTracks(tracks) => {
                self.push_ui_update(UiUpdate::VideoTracks(selectable_video_track_info(&tracks)));
                DecoderDrain::Continue
            }
            DecoderOutput::SubtitleTracks(tracks) => self.handle_subtitle_tracks_output(&tracks),
            DecoderOutput::SubtitleCues(cues) => {
                self.append_manifest_subtitle_cues(cues);
                DecoderDrain::Continue
            }
            DecoderOutput::TimedMetadata(metadata) => {
                self.append_timed_metadata(metadata);
                DecoderDrain::Continue
            }
            DecoderOutput::NetworkThroughput(bits_per_second) => {
                self.observability
                    .record_network_throughput(bits_per_second);
                DecoderDrain::Continue
            }
            #[cfg(target_os = "android")]
            DecoderOutput::OfflineDrmKeySetChanged(key_set) => {
                self.emit_event(VideoEvent::OfflineDrmKeySetChanged { key_set });
                DecoderDrain::Continue
            }
            DecoderOutput::StreamingAudioOpened(player) => {
                self.handle_streaming_audio_opened(player, should_play)
            }
            #[cfg(target_os = "android")]
            DecoderOutput::OffloadedAudioOpened {
                controller,
                output_path,
            } => {
                self.playback_output_path = output_path;
                self.handle_playback_audio_opened(
                    PlaybackAudio::new_offloaded(controller),
                    should_play,
                )
            }
            #[cfg(target_os = "android")]
            DecoderOutput::TunneledVideoOutput { presentation_time } => {
                if !self.control_flags.seek_inflight {
                    self.commit_presented_video_frame(presentation_time, should_play);
                }
                DecoderDrain::Continue
            }
            DecoderOutput::Ended => self.handle_decoder_ended(),
            DecoderOutput::Error(message) => {
                self.handle_decoder_error(message);
                DecoderDrain::Return
            }
        }
    }

    fn handle_live_window_output(
        &mut self,
        window: Option<EngineLiveWindow>,
        playback_rate_range: Option<EngineLivePlaybackRateRange>,
    ) -> DecoderDrain {
        self.live_window = window;
        self.live_playback_rate_range = playback_rate_range;
        let window = window.map(|window| {
            LiveWindow::new(
                window.seekable_start(),
                window.seekable_end(),
                window.live_edge(),
                window.target_position(),
            )
        });
        self.push_ui_update(UiUpdate::LiveWindow(window));
        DecoderDrain::Continue
    }

    fn handle_subtitle_tracks_output(
        &mut self,
        tracks: &[SelectableSubtitleTrack],
    ) -> DecoderDrain {
        self.replace_manifest_subtitle_tracks(tracks);
        if let Err(message) = self.sync_selected_subtitle_track() {
            self.set_subtitle_text(None);
            if self.source_flags.subtitle_error == ErrorReportState::Clear {
                self.emit_event(VideoEvent::Error { message });
                self.source_flags.subtitle_error = ErrorReportState::Reported;
            }
        }
        DecoderDrain::Continue
    }

    fn handle_decoder_opened(
        &mut self,
        duration: Duration,
        has_audio: bool,
        video_dimensions: (u32, u32),
        color_info: VideoColorInfo,
        should_play: bool,
    ) -> DecoderDrain {
        tracing::info!(
            "video decoder opened duration={:.3}s",
            duration.as_secs_f64()
        );
        self.duration = duration;
        self.video_dimensions = Some(video_dimensions);
        let source_label = self.source.as_str().to_owned();
        self.update_color_profile(color_info, &source_label);
        if has_audio && self.audio.player.is_none() {
            self.handle_decoder_error(String::from(
                "decoder declared audio without transferring its playback output owner",
            ));
            return DecoderDrain::Return;
        }
        if !has_audio && let Some(player) = self.audio.player.take() {
            player.stop();
        }
        self.update_ui_progress();
        if self.media_session.is_none() {
            self.media_session = MediaSessionState::new(&self.source, duration);
            if self.media_session.is_some() {
                self.ensure_media_command_poller();
            }
        }
        if !self.playback_flags.ready_sent {
            self.emit_event(VideoEvent::PlaybackOutputPathChanged {
                path: self.playback_output_path,
            });
            self.emit_event(VideoEvent::ReadyToPlay);
            self.playback_flags.ready_sent = true;
        }
        self.sync_audio_playback(should_play);
        self.sync_picture_in_picture_controller(should_play);
        DecoderDrain::Continue
    }

    fn handle_decoder_seek_completed(&mut self, pts: Duration, should_play: bool) {
        self.control_flags.seek_inflight = false;
        self.pending_frame = None;
        self.timed_metadata.clear();
        #[cfg(target_os = "android")]
        {
            self.pending_protected_frame = None;
        }
        if self.active_subtitle_is_manifest() {
            self.subtitle_cues.clear();
            self.set_subtitle_text(None);
        }
        self.playback_flags.ended_sent = false;
        self.last_reported_progress = self.timeline_progress(pts);
        self.set_playback_position(pts, should_play);
        self.sync_audio_playback(should_play);
        self.sync_media_session(should_play);
        self.update_ui_progress();
    }

    fn handle_decoder_frame(&mut self, decoded: EngineDecodedVideoFrame) -> DecoderDrain {
        if self.control_flags.seek_inflight {
            return DecoderDrain::Continue;
        }
        if decoded.color_info() != self.color_profile {
            let source_label = self.source.as_str().to_owned();
            self.update_color_profile(decoded.color_info(), &source_label);
        }
        self.pending_frame = Some(decoded);
        self.playback_flags.ended_sent = false;
        self.decoder_waiting_for_download = None;
        DecoderDrain::Break
    }

    fn handle_streaming_audio_opened(
        &mut self,
        player: StreamingAudioPlayer,
        should_play: bool,
    ) -> DecoderDrain {
        self.handle_playback_audio_opened(PlaybackAudio::new(player), should_play)
    }

    fn handle_playback_audio_opened(
        &mut self,
        player: PlaybackAudio,
        should_play: bool,
    ) -> DecoderDrain {
        if let Some(previous) = self.audio.player.take() {
            previous.stop();
        }
        if let Err(error) = player.pause() {
            self.handle_decoder_error(format!(
                "failed to initialize playback audio state: {error}"
            ));
            return DecoderDrain::Return;
        }
        self.audio.player = Some(player);
        self.audio.last_applied_volume = None;
        self.audio.last_applied_playback_rate = None;
        self.audio.last_applied_preserve_pitch = None;
        self.audio.last_applied_skip_silence = None;
        self.sync_audio_volume();
        self.sync_audio_skip_silence();
        if self.playback_flags.ready_sent {
            self.sync_audio_playback(should_play);
        }
        DecoderDrain::Continue
    }

    fn handle_decoder_ended(&mut self) -> DecoderDrain {
        if self.control_flags.seek_inflight {
            return DecoderDrain::Continue;
        }
        tracing::info!("video decoder reached end");
        if self.is_source_downloading() {
            self.handle_downloading_decoder_end();
            return DecoderDrain::Return;
        }

        self.set_buffering(false);
        if let Some(audio) = self.audio.player.as_ref()
            && let Err(error) = audio.finish()
        {
            self.handle_decoder_error(format!("failed to finalize streaming audio: {error}"));
            return DecoderDrain::Return;
        }
        self.playback_flags.decoder_lifecycle = DecoderLifecycle::Exhausted;
        DecoderDrain::Break
    }

    fn handle_downloading_decoder_end(&mut self) {
        let now = Instant::now();
        if self.is_realtime_policy() {
            self.set_buffering(false);
        } else {
            self.set_buffering(true);
            self.maybe_emit_buffer_level(now);
            if self.estimated_buffered_ahead_ms(now) < self.playback_policy.vod_resume_buffer_ms() {
                return;
            }
        }

        self.decoder_waiting_for_download = Some(self.download_generation);
    }

    fn loop_decoder_from_start(&mut self, should_play: bool) {
        if let Err(message) = self.restart_decoder_from_position(Duration::ZERO) {
            self.stop_decode_worker();
            self.fail_playback(message);
            return;
        }
        self.last_reported_progress = 0.0;
        self.set_playback_position(Duration::ZERO, should_play);
        self.pause_audio_for_seek();
        self.update_ui_progress();
    }

    fn finish_decoder_playback(&mut self) {
        self.set_play_requested(false);
        self.stop_decode_worker();
        self.set_playback_position(self.duration, false);
        self.sync_audio_playback(false);
        self.sync_media_session(false);
    }

    fn maybe_finish_exhausted_playback(&mut self, should_play: bool, now: Instant) -> bool {
        if self.playback_flags.decoder_lifecycle != DecoderLifecycle::Exhausted
            || self.pending_frame.is_some()
        {
            return false;
        }
        if self
            .audio
            .player
            .as_ref()
            .map(PlaybackAudio::buffered_duration)
            .is_some_and(|buffered| buffered > PRESENT_TOLERANCE)
        {
            return false;
        }
        if self
            .playback_position(now)
            .saturating_add(PRESENT_TOLERANCE)
            < self.duration
        {
            return false;
        }

        self.playback_flags.decoder_lifecycle = DecoderLifecycle::Active;
        if !self.playback_flags.ended_sent {
            self.emit_event(VideoEvent::Ended);
            self.playback_flags.ended_sent = true;
        }
        if self.playback.repeat.snapshot() == RepeatMode::One {
            self.loop_decoder_from_start(should_play);
        } else if self.has_next.snapshot() {
            request_next(&self.controller);
            self.stop_decode_worker();
            self.sync_audio_playback(false);
        } else {
            self.finish_decoder_playback();
        }
        true
    }

    fn handle_decoder_error(&mut self, message: String) {
        tracing::warn!("video decoder error: {message}");
        self.control_flags.seek_inflight = false;
        self.stop_decode_worker();
        self.pending_frame = None;
        self.set_play_requested(false);
        self.playback_flags.decoder_lifecycle = DecoderLifecycle::Failed;
        self.fail_playback(message);
    }

    fn maybe_seek_from_ui(&mut self) {
        let generation = self.playback.seek_generation.snapshot();
        if self.last_handled_seek_generation == Some(generation) {
            return;
        }
        self.last_handled_seek_generation = Some(generation);

        let requested =
            Duration::from_secs_f64(self.playback.seek_target_seconds.snapshot().max(0.0));
        if requested.abs_diff(self.playback_position(Instant::now())) <= SEEK_POSITION_EPSILON {
            self.pending_seek_request = None;
            return;
        }

        self.queue_seek_request(requested, false);
    }

    fn reconcile_frame_step_requests(&mut self) {
        let forward_generation = self.playback.step_forward_generation.snapshot();
        let backward_generation = self.playback.step_backward_generation.snapshot();
        self.pending_forward_steps = self
            .pending_forward_steps
            .saturating_add(forward_generation.wrapping_sub(self.last_step_forward_generation));
        self.pending_backward_steps = self
            .pending_backward_steps
            .saturating_add(backward_generation.wrapping_sub(self.last_step_backward_generation));
        self.last_step_forward_generation = forward_generation;
        self.last_step_backward_generation = backward_generation;

        if self.playback_policy.get_power() != PlaybackPowerPolicy::PlatformManaged
            && (self.pending_forward_steps > 0 || self.pending_backward_steps > 0)
        {
            self.pending_forward_steps = 0;
            self.pending_backward_steps = 0;
            self.emit_event(VideoEvent::Error {
                message: String::from(
                    "frame stepping requires decoded video-frame access and is incompatible with a required offload/tunneling path",
                ),
            });
            return;
        }

        if self.pending_frame_step.is_some() {
            return;
        }
        if self.pending_backward_steps > 0 {
            self.pending_backward_steps -= 1;
            let Some(target) = self.presented_frame_history.rewind() else {
                self.emit_event(VideoEvent::Error {
                    message: String::from(
                        "backward frame stepping requires a previous frame retained within the playback buffer",
                    ),
                });
                return;
            };
            self.pending_frame_step = Some(FrameStepDirection::Backward);
            self.queue_seek_request(target, false);
            return;
        }
        if self.pending_forward_steps == 0 {
            return;
        }
        self.pending_forward_steps -= 1;
        if self.decode_worker.is_none()
            || (self.playback_flags.decoder_lifecycle == DecoderLifecycle::Exhausted
                && self.pending_video_presentation_time().is_none())
        {
            self.emit_event(VideoEvent::Error {
                message: String::from("forward frame stepping reached the end of decoded media"),
            });
            return;
        }
        self.pending_frame_step = Some(FrameStepDirection::Forward);
    }

    fn maybe_enter_picture_in_picture(&mut self) {
        let Some(player) = self.player.as_ref() else {
            return;
        };

        let request = player.picture_in_picture_request.snapshot();
        if self.last_handled_picture_in_picture_request == Some(request) {
            return;
        }
        self.last_handled_picture_in_picture_request = Some(request);

        if request == 0 {
            return;
        }

        let aspect_ratio = self.current_video_dimensions();
        // `enter` awaits a main-thread hop on Apple, so it runs as a detached
        // task on the local executor rather than blocking this synchronous pump.
        let host_id = self.picture_in_picture_host_id;
        let updates = self.ui_updates.updates.clone();
        spawn_local(async move {
            let mut controller = PictureInPictureController::new(host_id);
            if let Err(error) = controller.enter(aspect_ratio).await {
                let _ = updates.try_send(UiUpdate::Event(VideoEvent::Error {
                    message: error.to_string(),
                }));
            }
        })
        .detach();
    }

    fn picture_in_picture_controller_state(
        &self,
        should_play: bool,
    ) -> PictureInPictureControllerState {
        let active = self.player.is_some()
            && (self.playback_flags.ready_sent || self.playback_flags.first_frame_presented);
        PictureInPictureControllerState::new(
            self.picture_in_picture_host_id,
            active,
            active && should_play,
            self.current_video_dimensions(),
        )
    }

    fn sync_picture_in_picture_controller(&mut self, should_play: bool) {
        let state = self.picture_in_picture_controller_state(should_play);
        if self.last_picture_in_picture_controller_state == Some(state) {
            return;
        }
        self.last_picture_in_picture_controller_state = Some(state);
        self.dispatch_picture_in_picture_sync(state, false);
    }

    /// Delivers a `PictureInPictureController::sync` for this host.
    ///
    /// On Apple `sync` asserts the process main thread — true for the
    /// renderer's local executor in a running app but not under the headless
    /// test harness — so the call is routed through waterkit's main-queue hop
    /// in a detached task. `log_only` reports failures through `tracing` for
    /// teardown, when the UI update channel is already going away.
    fn dispatch_picture_in_picture_sync(
        &self,
        state: PictureInPictureControllerState,
        log_only: bool,
    ) {
        #[cfg(any(target_os = "ios", target_os = "macos"))]
        {
            let host_id = self.picture_in_picture_host_id;
            let updates = self.ui_updates.updates.clone();
            spawn_local(async move {
                let mut controller = PictureInPictureController::new(host_id);
                if let Err(error) =
                    waterkit_core::apple::on_main(move |_| controller.sync(state)).await
                {
                    if log_only {
                        tracing::error!(%error, "failed to clear picture-in-picture controller");
                    } else {
                        let _ = updates.try_send(UiUpdate::Event(VideoEvent::Error {
                            message: error.to_string(),
                        }));
                    }
                }
            })
            .detach();
        }
        #[cfg(not(any(target_os = "ios", target_os = "macos")))]
        if let Err(error) =
            PictureInPictureController::new(self.picture_in_picture_host_id).sync(state)
        {
            if log_only {
                tracing::error!(%error, "failed to clear picture-in-picture controller");
            } else {
                self.emit_event(VideoEvent::Error {
                    message: error.to_string(),
                });
            }
        }
    }

    fn clear_picture_in_picture_controller(&mut self) {
        self.last_picture_in_picture_controller_state = None;
        self.dispatch_picture_in_picture_sync(
            PictureInPictureControllerState::new(
                self.picture_in_picture_host_id,
                false,
                false,
                None,
            ),
            true,
        );
    }

    fn emit_picture_in_picture_changed(&mut self, active: bool) {
        if self.last_picture_in_picture_active == Some(active) {
            return;
        }

        self.last_picture_in_picture_active = Some(active);
        self.emit_event(VideoEvent::PictureInPictureChanged { active });
    }

    #[cfg(target_os = "android")]
    fn reconcile_picture_in_picture_status(&mut self, now: Instant) {
        if now < self.next_picture_in_picture_status_poll {
            return;
        }
        self.next_picture_in_picture_status_poll = now + PICTURE_IN_PICTURE_STATUS_POLL_INTERVAL;
        let active =
            match PictureInPictureController::new(self.picture_in_picture_host_id).is_active() {
                Ok(active) => active,
                Err(error) => {
                    self.emit_event(VideoEvent::Error {
                        message: error.to_string(),
                    });
                    return;
                }
            };
        self.emit_picture_in_picture_changed(active);
    }

    fn apply_pending_seek_if_due(&mut self, should_play: bool) {
        let Some(requested) = self.pending_seek_request else {
            return;
        };

        let now = Instant::now();
        if self
            .last_seek_restart_at
            .is_some_and(|last| now.saturating_duration_since(last) < SEEK_RESTART_THROTTLE)
        {
            return;
        }

        self.last_seek_restart_at = Some(now);
        self.pending_seek_request = None;

        self.pending_frame = None;
        if self.pending_frame_step != Some(FrameStepDirection::Backward) {
            self.presented_frame_history.clear();
        }
        #[cfg(target_os = "android")]
        {
            self.pending_protected_frame = None;
        }
        self.playback_flags.ended_sent = false;
        self.control_flags.seek_inflight = true;

        self.set_playback_position(requested, should_play);
        self.last_reported_progress = self.timeline_progress(requested);
        self.pause_audio_for_seek();

        if let Some(worker) = self.decode_worker.as_ref() {
            worker.request_seek(requested);
        } else if let Err(message) = self.restart_decoder_from_position(requested) {
            self.control_flags.seek_inflight = false;
            self.fail_playback(message);
            return;
        }

        self.set_buffering(true);
        self.sync_media_session(should_play);
        self.update_ui_progress();
    }

    fn update_ui_progress(&self) {
        if self.player.is_none() {
            return;
        }

        let position = self.playback_position(Instant::now());
        let progress = self.timeline_progress(position);
        self.push_progress_update(progress);
        self.push_ui_update(UiUpdate::Duration(self.duration.as_secs_f64()));
        self.push_position_update(position.as_secs_f64());
    }

    /// One pump tick: reconciles UI state, polls commands, and runs the
    /// decode → present step. Called by the pump task installed in
    /// [`VideoRenderer::install_pump`].
    fn step_playback(&mut self) {
        self.sync_warp_params();
        self.reconcile_source();
        self.reconcile_audio_track_selection();
        self.reconcile_video_track_selection();
        self.reconcile_subtitle_track_selection();
        self.poll_source_download_updates();
        if let Err(message) = self.ensure_subtitle_cues() {
            self.set_subtitle_text(None);
            if self.source_flags.subtitle_error == ErrorReportState::Clear {
                self.emit_event(VideoEvent::Error { message });
                self.source_flags.subtitle_error = ErrorReportState::Reported;
            }
        }

        self.reconcile_play_request_from_ui();
        self.poll_media_commands();
        self.poll_picture_in_picture_commands();

        if self.decode_worker.is_none() && self.should_open_decode_worker() {
            self.open_decode_state(self.viewport.get());
        }

        let should_play = self.should_play();
        self.update_playing_state(should_play);
        self.sync_live_catch_up_rate(should_play, Instant::now());
        self.sync_playback_rate(should_play);
        self.sync_audio_volume();
        self.sync_audio_playback_params();
        self.sync_audio_skip_silence();
        self.maybe_seek_from_ui();
        self.reconcile_frame_step_requests();
        self.sync_picture_in_picture_controller(should_play);
        self.maybe_enter_picture_in_picture();
        #[cfg(target_os = "android")]
        self.reconcile_picture_in_picture_status(Instant::now());
        self.apply_pending_seek_if_due(should_play);
        self.drain_decoder_outputs(should_play);
        let now = Instant::now();
        if let Some(worker) = self.decode_worker.as_ref() {
            worker.update_buffered_duration(self.estimated_buffered_ahead(now));
        }
        self.sync_subtitle_text(now);
        self.sync_timed_metadata(now);
        self.maybe_emit_buffer_level(now);
        self.maybe_emit_playback_metrics(now);

        if self.decode_worker.is_none() {
            return;
        }

        if !should_play
            && self.pending_video_presentation_time().is_none()
            && self.presenter.last_presented().is_some()
        {
            self.set_buffering(false);
            self.sync_media_session(false);
            return;
        }

        if should_play && self.should_enter_vod_stall_buffering(now) {
            self.set_buffering(true);
        }

        if should_play && self.should_wait_for_vod_buffer(now) {
            self.set_buffering(true);
            return;
        }

        if self.maybe_finish_exhausted_playback(should_play, now) {
            return;
        }

        #[cfg(target_os = "android")]
        if self.present_protected_frame_if_due(should_play, now) {
            return;
        }

        if !self.can_present() {
            return;
        }
        let Some(pending) = self.pending_frame.as_ref() else {
            return;
        };
        let pending_pts = pending.timing().presentation_time();

        let present_immediately =
            self.presenter.last_presented().is_none() || self.pending_frame_step.is_some();
        let due = should_play
            && self
                .playback_position(now)
                .saturating_add(PRESENT_TOLERANCE)
                >= pending_pts;

        if !(present_immediately || due) {
            return;
        }

        let Some(decoded) = self.pending_frame.take() else {
            return;
        };

        let pts = decoded.timing().presentation_time();
        match self.present_decoded_frame(decoded) {
            Ok(true) => self.commit_presented_video_frame(pts, should_play),
            Ok(false) => {}
            Err(message) => self.fail_playback(message),
        }
    }

    #[cfg(target_os = "android")]
    fn present_protected_frame_if_due(&mut self, should_play: bool, now: Instant) -> bool {
        let Some(pending) = self.pending_protected_frame else {
            return false;
        };
        let present_immediately =
            !self.playback_flags.first_frame_presented || self.pending_frame_step.is_some();
        let due = should_play
            && self
                .playback_position(now)
                .saturating_add(PRESENT_TOLERANCE)
                >= pending.presentation_time;
        if !(present_immediately || due) {
            return true;
        }
        let Some(worker) = self.decode_worker.as_ref() else {
            return true;
        };
        worker.present_protected(pending.sequence, Duration::ZERO);
        self.pending_protected_frame = None;
        self.commit_presented_video_frame(pending.presentation_time, should_play);
        true
    }

    fn commit_presented_video_frame(&mut self, pts: Duration, should_play: bool) {
        self.presented_frame_history.record(pts);
        self.pending_frame_step = None;
        let progress = self.timeline_progress(pts);
        let now = Instant::now();
        if !self.playback_flags.first_frame_presented {
            tracing::info!(
                "first video frame presented pts={:.3}s progress={:.3}",
                pts.as_secs_f64(),
                progress
            );
            self.playback_flags.first_frame_presented = true;
            self.observability.record_first_frame(now);
            self.first_frame_ledger.fulfil();
        }
        self.set_playback_position(pts, should_play);
        self.sync_subtitle_text(now);
        self.sync_timed_metadata(now);
        self.set_buffering(false);
        self.sync_picture_in_picture_controller(should_play);

        if self.player.is_some() {
            self.push_progress_update(progress);
            self.push_position_update(pts.as_secs_f64());
            self.last_reported_progress = progress;
        }

        self.sync_media_session(should_play);
        self.maybe_finish_exhausted_playback(should_play, Instant::now());
    }

    fn current_video_dimensions(&self) -> Option<(u32, u32)> {
        if let Some(frame) = self.pending_frame.as_ref() {
            return Some((frame.width().max(1), frame.height().max(1)));
        }

        self.presenter
            .last_presented()
            .map(|frame| (frame.width().max(1), frame.height().max(1)))
            .or(self.video_dimensions)
    }

    /// Measures the surface against a layout proposal. The picture fills it:
    /// a `Fit` video's aspect ratio is kept by the [`fit_video`] layout around
    /// the surface, which proposes exactly the size the ratio gives.
    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        if let (Some(width), Some(height)) = (proposal.width, proposal.height) {
            self.viewport.set(Some((
                width.max(0.0).to_u32().unwrap_or(u32::MAX),
                height.max(0.0).to_u32().unwrap_or(u32::MAX),
            )));
        }
        fill_proposal(proposal)
    }

    /// Snapshot of the shader-side warp state: the live spherical camera, or
    /// nothing for aspect-fill (the crop resolves against the render size).
    fn warp_params(&self) -> WarpParams {
        WarpParams {
            video_size: self.current_video_dimensions().unwrap_or((1, 1)),
            spherical: match &self.projection {
                VideoProjection::Equirectangular(projection) => {
                    Some(SphericalState::read(projection))
                }
                VideoProjection::Rectilinear => None,
            },
        }
    }

    /// Publishes the current warp params to the content and asks it for a
    /// redraw, so camera gestures repaint without waiting for a new frame.
    fn sync_warp_params(&self) {
        let Some(inbox) = self.warp_inbox.as_ref() else {
            return;
        };
        let redraw = {
            let mut slot = lock_warp_inbox(inbox);
            slot.params = self.warp_params();
            slot.redraw.clone()
        };
        if let Some(redraw) = redraw {
            redraw.request_redraw();
        }
    }
}

fn is_remote_url(url: &Url) -> bool {
    matches!(url.scheme(), Some("http" | "https"))
}

fn local_source_path(url: &Url) -> PathBuf {
    PathBuf::from(url.as_str())
}

fn cached_remote_asset_path(url: &Url, default_extension: &str) -> PathBuf {
    let cache_root = WaterFs::cache_dir()
        .expect("self-drawn video playback requires a platform cache directory")
        .join("waterui")
        .join("video");
    let remote_url = StreamingUrl::parse(url.as_str())
        .expect("remote WaterUI video URL must be a valid absolute URL");
    AssetCache::new(cache_root).path_for(&remote_url, default_extension)
}

fn cached_video_path(url: &Url) -> PathBuf {
    cached_remote_asset_path(url, "mp4")
}

fn cached_subtitle_path(url: &Url) -> PathBuf {
    cached_remote_asset_path(url, "vtt")
}

fn start_asset_download(url: &str, destination: PathBuf) -> (PathBuf, Receiver<DownloadUpdate>) {
    let (sender, receiver) = mpsc::channel();

    let remote_url = match StreamingUrl::parse(url) {
        Ok(url) => url,
        Err(error) => {
            let _ = sender.send(DownloadUpdate::Failed(error.to_string()));
            return (destination, receiver);
        }
    };
    let progress_quantum = NonZeroUsize::new(DOWNLOAD_PROGRESS_REPORT_INTERVAL_BYTES)
        .expect("download progress interval must be non-zero");
    let request = match ProgressiveDownloadRequest::new_cached(
        remote_url,
        destination.clone(),
        progress_quantum,
    ) {
        Ok(request) => request,
        Err(error) => {
            let _ = sender.send(DownloadUpdate::Failed(error.to_string()));
            return (destination, receiver);
        }
    };
    let growing_path = request.destination().to_owned();
    let probe_path = growing_path.clone();
    spawn_local(async move {
        let mut last_probe = 0usize;
        let mut ready_sent = false;
        let result = download(request, |event| {
            let transfer_finished = matches!(event, DownloadEvent::Finished(_));
            let progress = match event {
                DownloadEvent::Started(progress)
                | DownloadEvent::Progress(progress)
                | DownloadEvent::Finished(progress) => progress,
            };
            let _ = sender.send(DownloadUpdate::Progress {
                bytes_written: progress.bytes_written,
                total_bytes: progress.total_bytes,
            });

            let should_probe = !transfer_finished
                && !ready_sent
                && progress.bytes_written >= STREAMING_MIN_READY_BYTES
                && progress.bytes_written.saturating_sub(last_probe)
                    >= STREAMING_PROBE_INTERVAL_BYTES;
            if should_probe {
                last_probe = progress.bytes_written;
                if VideoReader::open(&probe_path).is_ok() {
                    ready_sent = true;
                    let _ = sender.send(DownloadUpdate::Ready);
                }
            }
        })
        .await;
        match result {
            Ok(receipt) => {
                let _ = sender.send(DownloadUpdate::Finished(receipt.destination().to_owned()));
            }
            Err(error) => {
                let _ = sender.send(DownloadUpdate::Failed(error.to_string()));
            }
        }
    })
    .detach();

    (growing_path, receiver)
}

/// Publishes decoded frames to a [`FrameOutput`]: imports or writes their
/// planes on the output's device exactly once, then installs them in the
/// layer's mailbox as [`ExternalFrame`]s. Everything owned here is bound to
/// the output's device, so `retire` drops the whole set when the host is
/// rebuilt on another device.
#[derive(Default)]
struct ExternalFramePresenter {
    output: Option<FrameOutput>,
    uploader: Option<DecodedFrameUploader>,
    converter: Option<LinearRgbaConverter>,
    last_presented: Option<DecodedGpuFrame>,
}

impl ExternalFramePresenter {
    /// Installs the output and the per-device uploader and converter.
    fn start(&mut self, output: FrameOutput) {
        self.uploader = Some(DecodedFrameUploader::new());
        self.converter = Some(LinearRgbaConverter::new(output.device()));
        self.output = Some(output);
    }

    /// Drops the retired output and every resource bound to its device.
    fn retire(&mut self) {
        self.output = None;
        self.uploader = None;
        self.converter = None;
        self.last_presented = None;
    }

    /// Clears the retained presentation without retiring the output.
    fn reset(&mut self) {
        self.last_presented = None;
    }

    /// Whether a live output is installed.
    fn is_live(&self) -> bool {
        self.output
            .as_ref()
            .is_some_and(|output| !output.is_retired())
    }

    /// The frame the layer most recently presented, retained so its planes
    /// stay alive on screen until the next frame replaces them.
    const fn last_presented(&self) -> Option<&DecodedGpuFrame> {
        self.last_presented.as_ref()
    }

    /// The uploader's plane-import counters: `(imported, uploaded)`. A
    /// hardware-decoded frame adds to the first only — its planes reach the
    /// engine with no copy.
    #[cfg(all(test, target_os = "macos"))]
    fn plane_counters(&self) -> (u64, u64) {
        self.uploader.as_ref().map_or((0, 0), |uploader| {
            (uploader.imported_frames(), uploader.uploaded_frames())
        })
    }

    /// Uploads a decoded frame's planes on the output device and publishes
    /// them to the engine as an external frame.
    fn present(&mut self, decoded: EngineDecodedVideoFrame) -> Result<bool, String> {
        let Some(output) = self.output.as_ref() else {
            return Ok(false);
        };
        if output.is_retired() {
            self.retire();
            return Ok(false);
        }
        let color = decoded.color_info();
        let device = output.device().clone();
        let queue = output.queue().clone();
        let gpu = self
            .uploader
            .as_mut()
            .expect("frame uploader is installed with the frame output")
            .upload(decoded.into_frame(), &device, &queue);
        let frame = if let Some(frame_color) = engine_frame_color(color) {
            ExternalFrame::yuv(
                gpu.y_texture().clone(),
                gpu.uv_texture().clone(),
                frame_color,
            )
        } else {
            // The engine has no constant-luminance BT.2020 matrix; that
            // path converts to linear RGBA on the GPU and presents the
            // converted plane instead.
            let rgba = self
                .converter
                .as_ref()
                .expect("linear RGBA converter is installed with the frame output")
                .convert(&device, &queue, &gpu, color);
            ExternalFrame::rgb(rgba, RgbAlpha::Opaque, LINEAR_SRGB_FRAME_COLOR)
        };
        let frame = match frame {
            Ok(frame) => frame,
            Err(error) => {
                let message =
                    format!("decoded frame does not meet the external-frame contract: {error}");
                tracing::error!("{message}");
                return Err(message);
            }
        };
        if output.present(frame).is_ok() {
            self.last_presented = Some(gpu);
            Ok(true)
        } else {
            self.retire();
            Ok(false)
        }
    }
}

/// Bridges the renderer onto the view's own engine layer: decoded planes are
/// presented as external frames through the [`FrameOutput`] the layer hands
/// [`ExternalFrameSource::start`].
struct VideoExternalFrameSource {
    renderer: Rc<RefCell<VideoRenderer>>,
}

impl ExternalFrameSource for VideoExternalFrameSource {
    fn start(&mut self, output: FrameOutput) {
        self.renderer.borrow_mut().start_output(output);
    }

    fn is_opaque(&self) -> bool {
        true
    }

    fn intrinsic_size(&self) -> Option<Size> {
        self.renderer
            .borrow()
            .current_video_dimensions()
            .map(|(width, height)| {
                Size::new(
                    u32_to_f32(width, "video width"),
                    u32_to_f32(height, "video height"),
                )
            })
    }

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        self.renderer.borrow().measure(proposal)
    }

    fn preferred_surface_hdr(&self) -> Option<bool> {
        // The persistent renderer may switch between SDR and HDR sources, so
        // the view prefers a float surface; the engine maps SDR into it.
        Some(true)
    }
}

/// Mailbox between the UI thread's [`VideoRenderer`] and the render thread's
/// [`VideoWarpContent`]: the newest undrawn frame and the latest warp params.
#[derive(Default)]
struct WarpInbox {
    item: Option<WarpInboxItem>,
    params: WarpParams,
    redraw: Option<RedrawHandle>,
}

struct WarpInboxItem {
    serial: u64,
    frame: EngineDecodedVideoFrame,
}

/// Warp state the UI thread publishes; plain data so it can cross threads.
#[derive(Debug, Clone, Copy, Default)]
struct WarpParams {
    video_size: (u32, u32),
    spherical: Option<SphericalState>,
}

/// A snapshot of the spherical camera at pump time.
#[derive(Debug, Clone, Copy)]
struct SphericalState {
    yaw: Angle,
    pitch: Angle,
    vertical_field_of_view: Angle,
    stereo_layout: SphericalStereoLayout,
}

impl SphericalState {
    fn read(projection: &EquirectangularProjection) -> Self {
        let viewport = projection.viewport();
        Self {
            yaw: viewport.yaw(),
            pitch: viewport.pitch(),
            vertical_field_of_view: viewport.vertical_field_of_view(),
            stereo_layout: projection.layout(),
        }
    }
}

fn lock_warp_inbox(inbox: &Mutex<WarpInbox>) -> std::sync::MutexGuard<'_, WarpInbox> {
    inbox
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Colour of the codec's linear-RGBA output when it is presented as an
/// external frame: sRGB primaries, linear light, 203-nit reference white —
/// exactly what [`LinearRgbaConverter`] emits.
const LINEAR_SRGB_FRAME_COLOR: FrameColor = FrameColor {
    matrix: YuvMatrix::Bt709,
    range: YuvRange::Full,
    chroma_siting: ChromaSiting::CENTERED,
    primaries: Primaries::Bt709,
    transfer: Transfer::Linear,
    reference_white: 203.0,
    hlg_peak: 1.0,
};

/// Maps a decoded frame's colour metadata onto the engine's frame colour
/// vocabulary. `None` marks the constant-luminance BT.2020 matrix the engine
/// has no entry for: that stream converts to linear RGBA first.
const fn engine_frame_color(color: VideoColorInfo) -> Option<FrameColor> {
    let matrix = match color.matrix {
        MatrixCoefficients::Bt601 => YuvMatrix::Bt601,
        MatrixCoefficients::Bt709 => YuvMatrix::Bt709,
        MatrixCoefficients::Bt2020NonConstantLuminance => YuvMatrix::Bt2020,
        MatrixCoefficients::Bt2020ConstantLuminance => return None,
    };
    Some(FrameColor {
        matrix,
        range: match color.range {
            ColorRange::Limited => YuvRange::Video,
            ColorRange::Full => YuvRange::Full,
        },
        // MPEG chroma siting: H.264/HEVC codestreams place chroma at the
        // left edge of the luma sample pair.
        chroma_siting: ChromaSiting::LEFT,
        primaries: match color.primaries {
            ColorPrimaries::Bt601 | ColorPrimaries::Bt709 => Primaries::Bt709,
            ColorPrimaries::DisplayP3 => Primaries::DisplayP3,
            ColorPrimaries::Bt2020 => Primaries::Bt2020,
        },
        transfer: match color.transfer {
            TransferFunction::Sdr => Transfer::Bt709,
            TransferFunction::Pq => Transfer::Pq,
            // `VideoColorInfo` carries no HLG peak; 1000 is the codified
            // nominal peak of an HLG signal.
            TransferFunction::Hlg => Transfer::Hlg,
        },
        reference_white: 203.0,
        hlg_peak: 1000.0,
    })
}

/// GPU-side warp path: draws the decoded frame through the spherical/fill
/// shader into the view's render texture. Frames arrive through the inbox as
/// [`EngineDecodedVideoFrame`]s and are imported or uploaded exactly once on
/// the render device by the content's own uploader.
struct VideoWarpContent {
    inbox: Arc<Mutex<WarpInbox>>,
    pipeline: Option<wgpu::RenderPipeline>,
    sampler: Option<wgpu::Sampler>,
    params: Option<wgpu::Buffer>,
    bind_group_layout: Option<wgpu::BindGroupLayout>,
    converter: Option<LinearRgbaConverter>,
    frame: Option<wgpu::Texture>,
    presented_serial: u64,
}

/// The warp shader's uniform, resolved against the render surface size.
#[derive(Debug, Clone, Copy)]
struct WarpUniform {
    crop: [f32; 4],
    yaw_radians: f32,
    pitch_radians: f32,
    vertical_field_of_view_radians: f32,
    stereo_layout: u32,
    surface_aspect_ratio: f32,
    mode: u32,
}

impl WarpUniform {
    const MODE_FILL: u32 = 0;
    const MODE_SPHERICAL: u32 = 1;

    /// Resolves the UI-side params against the render target size: the
    /// spherical camera's aspect or the aspect-fill crop window in UV space.
    fn resolve(params: WarpParams, surface_width: u32, surface_height: u32) -> Self {
        let surface_aspect_ratio = u32_to_f32(surface_width.max(1), "warp surface width")
            / u32_to_f32(surface_height.max(1), "warp surface height");
        params.spherical.map_or_else(
            || Self {
                crop: fill_crop(params.video_size, (surface_width, surface_height)),
                yaw_radians: 0.0,
                pitch_radians: 0.0,
                vertical_field_of_view_radians: 0.0,
                stereo_layout: 0,
                surface_aspect_ratio,
                mode: Self::MODE_FILL,
            },
            |state| Self {
                crop: [0.0, 0.0, 1.0, 1.0],
                yaw_radians: state.yaw.to_radians(),
                pitch_radians: state.pitch.to_radians(),
                vertical_field_of_view_radians: state.vertical_field_of_view.to_radians(),
                stereo_layout: match state.stereo_layout {
                    SphericalStereoLayout::Mono => 0,
                    SphericalStereoLayout::TopBottom => 1,
                    SphericalStereoLayout::LeftRight => 2,
                },
                surface_aspect_ratio,
                mode: Self::MODE_SPHERICAL,
            },
        )
    }

    fn to_bytes(self) -> [u8; 48] {
        let mut bytes = [0_u8; 48];
        for (index, value) in self.crop.iter().enumerate() {
            bytes[index * 4..index * 4 + 4].copy_from_slice(&value.to_ne_bytes());
        }
        bytes[16..20].copy_from_slice(&self.yaw_radians.to_ne_bytes());
        bytes[20..24].copy_from_slice(&self.pitch_radians.to_ne_bytes());
        bytes[24..28].copy_from_slice(&self.vertical_field_of_view_radians.to_ne_bytes());
        bytes[28..32].copy_from_slice(&self.stereo_layout.to_ne_bytes());
        bytes[32..36].copy_from_slice(&self.surface_aspect_ratio.to_ne_bytes());
        bytes[36..40].copy_from_slice(&self.mode.to_ne_bytes());
        bytes
    }
}

/// The aspect-fill crop window in UV space: `origin.xy` then `size.xy`. The
/// crop keeps the frame centered while sampling only the region that covers
/// the surface at equal scale on both axes.
fn fill_crop(
    (video_width, video_height): (u32, u32),
    (surface_width, surface_height): (u32, u32),
) -> [f32; 4] {
    let video_ratio = u32_to_f32(video_width.max(1), "video width")
        / u32_to_f32(video_height.max(1), "video height");
    let surface_ratio = u32_to_f32(surface_width.max(1), "surface width")
        / u32_to_f32(surface_height.max(1), "surface height");
    if surface_ratio > video_ratio {
        let visible = (video_ratio / surface_ratio).clamp(0.0, 1.0);
        let crop = (1.0 - visible) * 0.5;
        [0.0, crop, 1.0, 2.0f32.mul_add(-crop, 1.0)]
    } else {
        let visible = (surface_ratio / video_ratio).clamp(0.0, 1.0);
        let crop = (1.0 - visible) * 0.5;
        [crop, 0.0, 2.0f32.mul_add(-crop, 1.0), 1.0]
    }
}

/// [`GpuContent`] for the spherical and aspect-fill presentations.
impl GpuContent for VideoWarpContent {
    type Params = ();

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        fill_proposal(proposal)
    }

    fn setup(&mut self, gpu: &GpuContentContext<'_>) {
        self.converter = Some(LinearRgbaConverter::new(gpu.device()));
        self.bind_group_layout = Some(create_warp_bind_group_layout(gpu.device()));
        self.sampler = Some(create_warp_sampler(gpu.device()));
        self.params = Some(gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("Video warp params"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
        self.pipeline = Some(create_warp_pipeline(
            gpu.device(),
            self.bind_group_layout
                .as_ref()
                .expect("warp layout is installed"),
            gpu.format(),
        ));
        lock_warp_inbox(&self.inbox).redraw = Some(gpu.redraw().clone());
    }

    fn render(&mut self, frame: &mut GpuContentFrame<'_>) {
        let (item, params) = {
            let mut slot = lock_warp_inbox(&self.inbox);
            (slot.item.take(), slot.params)
        };

        if let Some(item) = item {
            let color = item.frame.color_info();
            // `DecodedFrameUploader` is not `Send` on Apple (its Metal
            // texture cache), so the warp content builds one per frame: a
            // cache only pays off when a pixel buffer is imported twice,
            // which the mailbox never does.
            let gpu_frame = DecodedFrameUploader::new().upload(
                item.frame.into_frame(),
                frame.device(),
                frame.queue(),
            );
            let texture = self
                .converter
                .as_ref()
                .expect("warp converter is installed in setup")
                .convert(frame.device(), frame.queue(), &gpu_frame, color);
            self.frame = Some(texture);
            self.presented_serial = item.serial;
        }

        let uniform = WarpUniform::resolve(params, frame.width(), frame.height());
        frame.queue().write_buffer(
            self.params
                .as_ref()
                .expect("warp params buffer is installed in setup"),
            0,
            &uniform.to_bytes(),
        );

        let mut encoder = frame
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Video warp encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Video warp pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: frame.view(),
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            });
            if let Some(texture) = self.frame.as_ref() {
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                let bind_group = frame
                    .device()
                    .create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("Video warp bind group"),
                        layout: self
                            .bind_group_layout
                            .as_ref()
                            .expect("warp layout is installed in setup"),
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::TextureView(&view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::Sampler(
                                    self.sampler
                                        .as_ref()
                                        .expect("warp sampler is installed in setup"),
                                ),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: self
                                    .params
                                    .as_ref()
                                    .expect("warp params buffer is installed in setup")
                                    .as_entire_binding(),
                            },
                        ],
                    });
                pass.set_pipeline(
                    self.pipeline
                        .as_ref()
                        .expect("warp pipeline is installed in setup"),
                );
                pass.set_bind_group(0, &bind_group, &[]);
                pass.draw(0..6, 0..1);
            }
        }
        frame.queue().submit([encoder.finish()]);
        frame.request_redraw();
    }

    fn is_opaque(&self) -> bool {
        true
    }

    fn preferred_surface_hdr(&self) -> Option<bool> {
        Some(true)
    }
}

fn create_warp_bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("Video warp bind group layout"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(48),
                },
                count: None,
            },
        ],
    })
}

fn create_warp_sampler(device: &wgpu::Device) -> wgpu::Sampler {
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("Video warp sampler"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    })
}

fn create_warp_pipeline(
    device: &wgpu::Device,
    bind_group_layout: &wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("Video warp pipeline layout"),
        bind_group_layouts: &[Some(bind_group_layout)],
        immediate_size: 0,
    });
    let (vertex, fragment) =
        SPHERICAL_VIDEO_SHADER.create_render_stages(device, "vs_warp", "fs_warp");
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("Video warp pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: vertex.module(),
            entry_point: Some(vertex.entry_point()),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: fragment.module(),
            entry_point: Some(fragment.entry_point()),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::REPLACE),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

impl Drop for VideoRenderer {
    fn drop(&mut self) {
        self.clear_picture_in_picture_controller();
        self.stop_decode_worker();
        if let Some(mut poller) = self.media_command_poller.take() {
            poller.stop();
        }
        if let Some(mut poller) = self.picture_in_picture_commands.poller.take() {
            poller.stop();
        }
        if let Some(player) = self.audio.player.take() {
            player.stop();
        }
    }
}

struct RedrawCommandPoller<T: Send + 'static> {
    stop: AsyncSender<()>,
    commands: Receiver<T>,
    handle: Option<thread::JoinHandle<()>>,
}

impl<T: Send + 'static> RedrawCommandPoller<T> {
    fn spawn(command_source: AsyncReceiver<T>, redraw_handle: RedrawHandle) -> Self {
        let (stop, stop_receiver) = async_channel::bounded(1);
        let (command_sender, commands) = mpsc::channel();
        let handle = thread::spawn(move || {
            futures::executor::block_on(async move {
                loop {
                    let command = command_source.recv().fuse();
                    let stopped = stop_receiver.recv().fuse();
                    futures::pin_mut!(command, stopped);
                    futures::select_biased! {
                        _ = stopped => break,
                        received = command => match received {
                            Ok(command) => {
                                if command_sender.send(command).is_err() {
                                    break;
                                }
                                redraw_handle.request_redraw();
                            }
                            Err(_) => break,
                        },
                    }
                }
            });
        });

        Self {
            stop,
            commands,
            handle: Some(handle),
        }
    }

    fn poll_command(&self) -> Option<T> {
        self.commands.try_recv().ok()
    }

    fn stop(&mut self) {
        self.stop.close();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl<T: Send + 'static> Drop for RedrawCommandPoller<T> {
    fn drop(&mut self) {
        self.stop();
    }
}

struct MediaSessionState {
    session: MediaSession,
    queue_navigation_controls: QueueNavigationControls,
    has_audio_focus: bool,
}

impl MediaSessionState {
    fn new(source: &Url, duration: Duration) -> Option<Self> {
        let session = match MediaSession::new() {
            Ok(session) => session,
            Err(error) => {
                tracing::warn!(%error, "system media session is unavailable for video playback");
                return None;
            }
        };
        if let Err(error) = session.set_metadata(
            &MediaMetadata::new()
                .with_title(source.as_str())
                .with_duration(duration),
        ) {
            tracing::warn!(%error, "failed to publish video metadata to the system media session");
        }
        Some(Self {
            session,
            queue_navigation_controls: QueueNavigationControls::disabled(),
            has_audio_focus: false,
        })
    }

    fn command_receiver(&self) -> AsyncReceiver<MediaCommand> {
        self.session.command_receiver()
    }

    fn sync(
        &mut self,
        playing: bool,
        hold_audio_focus: bool,
        position: Duration,
        playback_rate: f32,
        queue_navigation_controls: QueueNavigationControls,
    ) {
        if hold_audio_focus && !self.has_audio_focus {
            match self.session.request_audio_focus() {
                Ok(()) => self.has_audio_focus = true,
                Err(error) => {
                    tracing::warn!(%error, "failed to acquire audio focus for video playback");
                }
            }
        } else if !hold_audio_focus && self.has_audio_focus {
            if let Err(error) = self.session.abandon_audio_focus() {
                tracing::warn!(%error, "failed to release audio focus for video playback");
            }
            self.has_audio_focus = false;
        }

        self.queue_navigation_controls = queue_navigation_controls;

        let playback = if playing {
            PlaybackState::playing(position)
        } else {
            PlaybackState::paused(position)
        };
        let playback = if playing {
            playback.with_rate(f64::from(playback_rate))
        } else {
            playback
        }
        .with_queue_navigation_controls(self.queue_navigation_controls);
        if let Err(error) = self.session.set_playback_state(&playback) {
            tracing::warn!(%error, "failed to update the system video playback state");
        }
    }
}

impl Drop for MediaSessionState {
    fn drop(&mut self) {
        if let Err(error) = self.session.set_playback_state(
            &PlaybackState::stopped()
                .with_queue_navigation_controls(self.queue_navigation_controls),
        ) {
            tracing::warn!(%error, "failed to stop the system video playback state during teardown");
        }
        if self.has_audio_focus
            && let Err(error) = self.session.abandon_audio_focus()
        {
            tracing::warn!(%error, "failed to release video audio focus during teardown");
        }
        if let Err(error) = self.session.clear() {
            tracing::warn!(%error, "failed to clear the system video media session during teardown");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Angle, PlaybackObservability, PlaybackPolicy, PresentedFrameHistory, SphericalState,
        VideoColorInfo, VideoWarpContent, Volume, WarpInbox, WarpParams, WarpUniform,
        effective_audio_volume, engine_frame_color, fill_crop, lock_warp_inbox,
        next_audio_selection, next_subtitle_selection, next_video_selection,
        playback_clock_position, progress_for_position, resolve_selected_subtitle_index,
        runtime_sidecar_subtitle_tracks, runtime_subtitle_track_info,
        segmented_subtitle_track_selection, select_default_subtitle_track_index,
        select_live_catch_up_rate, should_enter_vod_stall_buffering, should_wait_for_vod_buffering,
        subtitle_track_info_labels, take_due_timed_metadata,
    };
    #[cfg(target_os = "macos")]
    use super::{ExternalFramePresenter, WarpInboxItem};
    use std::{
        cell::RefCell,
        fs,
        num::NonZeroU64,
        path::Path,
        rc::Rc,
        sync::{Arc, Mutex, mpsc},
        time::{Duration, Instant},
    };
    #[cfg(target_os = "macos")]
    use std::{path::PathBuf, process::Command};
    use waterkit_codec::DecodedPixelLayout;
    #[cfg(target_os = "macos")]
    use waterkit_video::VideoPlayer;
    use waterkit_video::{
        ColorPrimaries, ColorRange, ContentLightLevel, MatrixCoefficients,
        SubtitleTrackSelection as EngineSubtitleTrackSelection,
        TimedMetadata as EngineTimedMetadata, TransferFunction,
    };
    use waterui_graphics::backend::GpuContentLeaf;
    use waterui_graphics::{
        ExternalFrameSource, ExternalFrameView, FrameOutput, GpuView, RedrawHandle,
        gpu::{
            Display, ExternalFrameRenderer, FrameTime, GpuContentRenderer, GpuRuntime, Readback,
            interop::{ExternalFrame, Primaries, Transfer, YuvMatrix, YuvRange},
            wgpu,
        },
        offscreen::{OffscreenImage, OffscreenSize},
    };
    use waterui_video::{
        AudioTrackSelection, EquirectangularProjection, SphericalStereoLayout, SphericalViewport,
        SubtitleSelection, SubtitleTrack, VideoTrackSelection,
    };

    const VISUAL_WIDTH: u32 = 320;
    const VISUAL_HEIGHT: u32 = 180;
    const LIMITED_COLOR_BARS: [(u16, u16, u16); 8] = [
        (81, 90, 240),
        (145, 54, 34),
        (41, 240, 110),
        (210, 16, 146),
        (170, 166, 16),
        (106, 202, 222),
        (235, 128, 128),
        (16, 128, 128),
    ];

    #[test]
    fn playback_observability_keeps_source_lifetime_metrics_across_rebuffering() {
        let source_selected_at = Instant::now();
        let mut observability = PlaybackObservability::new(
            NonZeroU64::new(5_000_000).expect("initial bandwidth must be non-zero"),
            source_selected_at,
        );
        observability.record_first_frame(source_selected_at + Duration::from_millis(400));
        observability.record_dropped_video_frame();
        observability.record_network_throughput(
            NonZeroU64::new(12_000_000).expect("throughput must be non-zero"),
        );
        observability.record_buffering(true, true, source_selected_at + Duration::from_secs(1));

        let active = observability.snapshot(
            source_selected_at + Duration::from_millis(1_250),
            Duration::from_secs(8),
            Duration::from_secs(3),
            Some(-2.0),
        );
        assert_eq!(active.startup_time(), Duration::from_millis(400));
        assert_eq!(active.rebuffer_count(), 1);
        assert_eq!(active.rebuffer_duration(), Duration::from_millis(250));
        assert_eq!(active.dropped_video_frame_count(), 1);
        assert_eq!(active.observed_av_drift_ms(), Some(-2.0));

        observability.record_buffering(
            false,
            false,
            source_selected_at + Duration::from_millis(1_500),
        );
        let completed = observability.snapshot(
            source_selected_at + Duration::from_secs(2),
            Duration::from_secs(9),
            Duration::from_secs(2),
            None,
        );
        assert_eq!(completed.rebuffer_duration(), Duration::from_millis(500));
        assert_eq!(
            completed.observed_network_throughput_bps(),
            NonZeroU64::new(12_000_000)
        );
    }

    #[test]
    fn frame_history_rewinds_exactly_within_the_configured_window() {
        let mut history = PresentedFrameHistory::new(Duration::from_secs(2));
        history.record(Duration::from_secs(1));
        history.record(Duration::from_secs(2));
        history.record(Duration::from_secs(3));
        history.record(Duration::from_secs(4));

        assert_eq!(history.rewind(), Some(Duration::from_secs(3)));
        assert_eq!(history.rewind(), Some(Duration::from_secs(2)));
        assert_eq!(history.rewind(), None);
    }

    #[test]
    fn timed_metadata_queue_orders_deduplicates_and_drains_by_media_time() {
        let early = EngineTimedMetadata::new(
            "https://aomedia.org/emsg/ID3",
            "id3",
            1,
            Duration::from_secs(1),
            Duration::from_millis(250),
            b"early".to_vec(),
        );
        let late = EngineTimedMetadata::new(
            "urn:mpeg:dash:event:2012",
            "marker",
            2,
            Duration::from_secs(3),
            Duration::from_millis(500),
            b"late".to_vec(),
        );
        let mut queue = Vec::new();
        super::merge_timed_metadata(&mut queue, vec![late.clone(), early.clone(), early.clone()]);

        assert_eq!(queue, vec![early.clone(), late.clone()]);
        assert_eq!(
            take_due_timed_metadata(&mut queue, Duration::from_secs(2)),
            vec![early]
        );
        assert_eq!(queue, vec![late]);
    }

    /// A source that hands every `FrameOutput` a host layer starts it with
    /// to the test, standing in for `VideoExternalFrameSource`.
    struct OutputProbe(Rc<RefCell<Vec<FrameOutput>>>);

    impl ExternalFrameSource for OutputProbe {
        fn start(&mut self, output: FrameOutput) {
            self.0.borrow_mut().push(output);
        }

        fn is_opaque(&self) -> bool {
            true
        }
    }

    fn output_probe() -> (ExternalFrameView, Rc<RefCell<Vec<FrameOutput>>>) {
        let outputs = Rc::new(RefCell::new(Vec::new()));
        (
            ExternalFrameView::new(OutputProbe(Rc::clone(&outputs))),
            outputs,
        )
    }

    fn visual_size() -> OffscreenSize {
        OffscreenSize::try_from_pixels(VISUAL_WIDTH, VISUAL_HEIGHT)
            .expect("visual dimensions must be valid")
    }

    /// The display the snapshots are taken under: unit scale, SDR headroom.
    const DISPLAY: Display = Display {
        scale: 1.0,
        headroom: 1.0,
    };

    /// A host texture in the float format a native host presents.
    fn host_target(device: &wgpu::Device) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("video visual target"),
            size: wgpu::Extent3d {
                width: VISUAL_WIDTH,
                height: VISUAL_HEIGHT,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    }

    /// Reads a presented `Rgba16Float` host texture back as sRGB8.
    fn read_target(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: &wgpu::Texture,
    ) -> OffscreenImage {
        let (width, height) = (target.width(), target.height());
        let row = width * 8;
        let padded = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("video visual readback"),
            size: u64::from(padded * height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("video visual readback encoder"),
        });
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(height),
                },
            },
            target.size(),
        );
        queue.submit([encoder.finish()]);
        let (mapped, done) = mpsc::channel();
        buffer.map_async(wgpu::MapMode::Read, .., move |result| {
            mapped.send(result).expect("the test waits for the map");
        });
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("the readback completes");
        done.recv()
            .expect("the map callback ran")
            .expect("the readback maps");
        let bytes = buffer
            .get_mapped_range(..)
            .expect("the mapped readback is readable");
        let pixels = (0..height)
            .flat_map(|y| {
                let start = usize::try_from(y * padded).expect("row offsets fit usize");
                bytes[start..start + usize::try_from(row).expect("row length fits usize")]
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|texel| {
                        core::array::from_fn(|channel| {
                            half::f16::from_le_bytes([texel[channel * 2], texel[channel * 2 + 1]])
                                .to_f32()
                        })
                    })
                    .collect::<Vec<[f32; 4]>>()
            })
            .collect();
        OffscreenImage::from_readback(&Readback {
            width,
            height,
            pixels,
        })
    }

    fn create_visual_yuv_textures(
        device: &wgpu::Device,
        layout: DecodedPixelLayout,
    ) -> (wgpu::Texture, wgpu::Texture) {
        // Integer formats: the engine samples the planes as raw YUV codes.
        let (y_format, uv_format) = match layout {
            DecodedPixelLayout::Nv12 => (wgpu::TextureFormat::R8Uint, wgpu::TextureFormat::Rg8Uint),
            DecodedPixelLayout::P010 => {
                (wgpu::TextureFormat::R16Uint, wgpu::TextureFormat::Rg16Uint)
            }
        };
        let create = |label, width, height, format| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };
        (
            create(
                "Video color visual Y",
                VISUAL_WIDTH,
                VISUAL_HEIGHT,
                y_format,
            ),
            create(
                "Video color visual UV",
                VISUAL_WIDTH / 2,
                VISUAL_HEIGHT / 2,
                uv_format,
            ),
        )
    }

    fn write_visual_color_bars(
        queue: &wgpu::Queue,
        y_texture: &wgpu::Texture,
        uv_texture: &wgpu::Texture,
        layout: DecodedPixelLayout,
    ) {
        let (y_plane, uv_plane, row_bytes) = visual_color_bar_planes(layout);
        queue.write_texture(
            y_texture.as_image_copy(),
            &y_plane,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row_bytes),
                rows_per_image: Some(VISUAL_HEIGHT),
            },
            y_texture.size(),
        );
        queue.write_texture(
            uv_texture.as_image_copy(),
            &uv_plane,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row_bytes),
                rows_per_image: Some(VISUAL_HEIGHT / 2),
            },
            uv_texture.size(),
        );
    }

    fn visual_color_bar_planes(layout: DecodedPixelLayout) -> (Vec<u8>, Vec<u8>, u32) {
        let bytes_per_component = match layout {
            DecodedPixelLayout::Nv12 => 1,
            DecodedPixelLayout::P010 => 2,
        };
        let row_bytes = VISUAL_WIDTH * bytes_per_component;
        let mut y_plane = Vec::with_capacity((row_bytes * VISUAL_HEIGHT) as usize);
        let mut uv_plane = Vec::with_capacity((row_bytes * VISUAL_HEIGHT / 2) as usize);
        for _ in 0..VISUAL_HEIGHT {
            for x in 0..VISUAL_WIDTH {
                let (y, _, _) = LIMITED_COLOR_BARS[color_bar_index(x)];
                extend_component(&mut y_plane, y, layout);
            }
        }
        for _ in 0..VISUAL_HEIGHT / 2 {
            for x in 0..VISUAL_WIDTH / 2 {
                let (_, u, v) = LIMITED_COLOR_BARS[color_bar_index(x * 2)];
                extend_component(&mut uv_plane, u, layout);
                extend_component(&mut uv_plane, v, layout);
            }
        }
        (y_plane, uv_plane, row_bytes)
    }

    fn color_bar_index(x: u32) -> usize {
        let color_bar_count = u32::try_from(LIMITED_COLOR_BARS.len())
            .expect("video visual color bar count must fit u32");
        usize::try_from((x * color_bar_count) / VISUAL_WIDTH)
            .expect("color bar index must fit usize")
    }

    fn extend_component(output: &mut Vec<u8>, component: u16, layout: DecodedPixelLayout) {
        match layout {
            DecodedPixelLayout::Nv12 => output.push(
                u8::try_from(component).expect("NV12 visual component must fit into eight bits"),
            ),
            DecodedPixelLayout::P010 => {
                output.extend_from_slice(&(component.saturating_mul(4) << 6).to_le_bytes());
            }
        }
    }

    /// Presents one hand-built bi-planar frame through a real engine layer:
    /// the same planes the decoder's uploader produces, wrapped in the same
    /// `ExternalFrame` the production presenter builds.
    fn export_external_frame_visual(
        runtime: &GpuRuntime,
        output_dir: &Path,
        file_name: &str,
        layout: DecodedPixelLayout,
        color: VideoColorInfo,
    ) {
        let context = runtime.context();
        let (device, queue) = (context.device(), context.queue());
        let (view, outputs) = output_probe();
        let mut renderer = pollster::block_on(ExternalFrameRenderer::new(
            runtime,
            context.clone(),
            &view.stream(),
            visual_size(),
            RedrawHandle::new(|| {}),
        ))
        .expect("the external frame renderer settles");
        let (y_texture, uv_texture) = create_visual_yuv_textures(device, layout);
        write_visual_color_bars(queue, &y_texture, &uv_texture, layout);
        let frame_color =
            engine_frame_color(color).expect("the test colour must be engine-representable");
        let frame = ExternalFrame::yuv(y_texture, uv_texture, frame_color)
            .expect("visual planes meet the frame contract");
        outputs.borrow()[0]
            .present(frame)
            .expect("the output is live");
        let target = host_target(device);
        pollster::block_on(renderer.present(&target, DISPLAY, FrameTime::now()))
            .expect("the frame presents");
        read_target(device, queue, &target)
            .save_png(output_dir.join(file_name))
            .expect("video color visual PNG must be saved");
    }

    /// Presents a real decoded frame through [`ExternalFramePresenter`] and
    /// the view's engine layer, then reads the composited host target.
    #[cfg(target_os = "macos")]
    fn export_playback_frame(
        runtime: &GpuRuntime,
        output_dir: &Path,
        clip: &Path,
        file_name: &str,
        skip_frames: usize,
    ) {
        let context = runtime.context();
        let (device, queue) = (context.device(), context.queue());
        let (view, outputs) = output_probe();
        let mut renderer = pollster::block_on(ExternalFrameRenderer::new(
            runtime,
            context.clone(),
            &view.stream(),
            visual_size(),
            RedrawHandle::new(|| {}),
        ))
        .expect("the external frame renderer settles");
        let mut presenter = ExternalFramePresenter::default();
        presenter.start(outputs.borrow()[0].clone());

        let mut player = VideoPlayer::open(clip).expect("the snapshot clip must open");
        let mut decoded = None;
        for _ in 0..=skip_frames {
            match player.next_frame().expect("the snapshot clip must decode") {
                Some(frame) => decoded = Some(frame),
                None => break,
            }
        }
        let decoded = decoded.expect("the clip must produce a mid-playback frame");
        assert!(
            presenter
                .present(decoded)
                .expect("decoded frame must meet external-frame contract"),
            "the decoded frame was presented to the output"
        );
        assert!(
            presenter.last_presented().is_some(),
            "the decoded frame was presented to the output"
        );
        // Zero-copy witness: VideoToolbox decodes on this VM are hardware
        // frames, so the presentation must have imported the planes in place
        // — the software upload path stays at zero and no intermediate
        // texture exists between the decoder's IOSurface and the engine.
        let (imported, uploaded) = presenter.plane_counters();
        assert_eq!(imported, 1, "the hardware frame imported in place");
        assert_eq!(uploaded, 0, "no software upload happened");

        let target = host_target(device);
        pollster::block_on(renderer.present(&target, DISPLAY, FrameTime::now()))
            .expect("the frame presents");
        let readback = read_target(device, queue, &target);
        readback
            .save_png(output_dir.join(file_name))
            .expect("playback frame PNG must be saved");
    }

    /// The equirectangular viewport every spherical visual draws.
    fn spherical_visual_projection() -> EquirectangularProjection {
        EquirectangularProjection::new(SphericalViewport::new(
            Angle::degrees(25.0),
            Angle::degrees(30.0),
            Angle::degrees(100.0),
        ))
        .stereo_layout(SphericalStereoLayout::Mono)
    }

    /// A [`VideoWarpContent`] wired to an empty inbox.
    fn spherical_warp_content() -> (Arc<Mutex<WarpInbox>>, VideoWarpContent) {
        let inbox = Arc::new(Mutex::new(WarpInbox::default()));
        let content = VideoWarpContent {
            inbox: Arc::clone(&inbox),
            pipeline: None,
            sampler: None,
            params: None,
            bind_group_layout: None,
            converter: None,
            frame: None,
            presented_serial: 0,
        };
        (inbox, content)
    }

    /// Renders `warp_content` into a host target and saves the readback.
    fn render_warp_visual(
        runtime: &GpuRuntime,
        output_dir: &Path,
        file_name: &str,
        warp_content: VideoWarpContent,
    ) {
        let context = runtime.context();
        let (device, queue) = (context.device(), context.queue());
        let mut leaf = GpuContentLeaf::from(GpuView::new(warp_content));
        let boxed = leaf.take_engine_content();
        let mut renderer = pollster::block_on(GpuContentRenderer::new(
            runtime,
            context.clone(),
            boxed,
            visual_size(),
            RedrawHandle::new(|| {}),
        ))
        .expect("the GPU content renderer settles");
        let target = host_target(device);
        pollster::block_on(renderer.present(&target, DISPLAY, FrameTime::now()))
            .expect("the frame presents");
        read_target(device, queue, &target)
            .save_png(output_dir.join(file_name))
            .expect("spherical video visual PNG must be saved");
    }

    /// Limited-range BT.709 code values to linear sRGB — the same decode
    /// `LinearRgbaConverter`'s `convert_to_linear_rgba` shader applies.
    fn bt709_limited_to_linear(y: u16, u: u16, v: u16) -> [f32; 3] {
        let y = (f32::from(y) - 16.0) / 219.0;
        let u = (f32::from(u) - 128.0) / 224.0;
        let v = (f32::from(v) - 128.0) / 224.0;
        let to_linear = |c: f32| {
            if c < 0.081 {
                c / 4.5
            } else {
                ((c + 0.099) / 1.099).powf(1.0 / 0.45)
            }
        };
        [
            to_linear(v.mul_add(1.5748, y)),
            to_linear(u.mul_add(-0.1873, v.mul_add(-0.4681, y))),
            to_linear(u.mul_add(1.8556, y)),
        ]
    }

    /// The visual color bars as the linear RGBA16F frame
    /// [`LinearRgbaConverter`] emits for a BT.709 SDR clip. Neither a
    /// `DecodedVideoFrame` nor a `GpuFrame` can be built outside the
    /// codec, so the warp content's converted frame is synthesized here.
    fn create_visual_linear_frame(device: &wgpu::Device, queue: &wgpu::Queue) -> wgpu::Texture {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("spherical visual frame"),
            size: wgpu::Extent3d {
                width: VISUAL_WIDTH,
                height: VISUAL_HEIGHT,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let mut pixels = Vec::with_capacity((VISUAL_WIDTH * VISUAL_HEIGHT * 8) as usize);
        for _ in 0..VISUAL_HEIGHT {
            for x in 0..VISUAL_WIDTH {
                let (y, u, v) = LIMITED_COLOR_BARS[color_bar_index(x)];
                for channel in bt709_limited_to_linear(y, u, v) {
                    pixels.extend_from_slice(&half::f16::from_f32(channel).to_le_bytes());
                }
                pixels.extend_from_slice(&half::f16::from_f32(1.0).to_le_bytes());
            }
        }
        queue.write_texture(
            texture.as_image_copy(),
            &pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(VISUAL_WIDTH * 8),
                rows_per_image: Some(VISUAL_HEIGHT),
            },
            texture.size(),
        );
        texture
    }

    /// Draws a synthetic frame through [`VideoWarpContent`]'s spherical
    /// pipeline into a host target: the same bars as the NV12 visual,
    /// through the same projection a decoded clip takes.
    fn export_spherical_video_visual(runtime: &GpuRuntime, output_dir: &Path) {
        let context = runtime.context();
        let (device, queue) = (context.device(), context.queue());
        let (inbox, mut warp_content) = spherical_warp_content();
        {
            let mut slot = lock_warp_inbox(&inbox);
            slot.params = WarpParams {
                video_size: (VISUAL_WIDTH, VISUAL_HEIGHT),
                spherical: Some(SphericalState::read(&spherical_visual_projection())),
            };
        }
        warp_content.frame = Some(create_visual_linear_frame(device, queue));
        render_warp_visual(
            runtime,
            output_dir,
            "nv12_equirectangular_mono.png",
            warp_content,
        );
    }

    /// Draws a real decoded frame through [`VideoWarpContent`]'s spherical
    /// pipeline into a host target.
    #[cfg(target_os = "macos")]
    fn export_spherical_playback_visual(runtime: &GpuRuntime, output_dir: &Path, clip: &Path) {
        let mut player = VideoPlayer::open(clip).expect("the spherical clip must open");
        let decoded = player
            .next_frame()
            .expect("the spherical clip must decode")
            .expect("the spherical clip has a first frame");
        let (inbox, warp_content) = spherical_warp_content();
        {
            let mut slot = lock_warp_inbox(&inbox);
            slot.params = WarpParams {
                video_size: (decoded.width().max(1), decoded.height().max(1)),
                spherical: Some(SphericalState::read(&spherical_visual_projection())),
            };
            slot.item = Some(WarpInboxItem {
                serial: 1,
                frame: decoded,
            });
        }
        render_warp_visual(
            runtime,
            output_dir,
            "nv12_equirectangular_mono.after.png",
            warp_content,
        );
    }

    /// Encodes a short color-bar clip, or `None` when no ffmpeg is installed.
    #[cfg(target_os = "macos")]
    fn encode_clip(file_name: &str, args: &[&str]) -> Option<PathBuf> {
        let path = std::env::temp_dir().join(file_name);
        let status = Command::new("ffmpeg")
            .arg("-y")
            .args(args)
            .arg(&path)
            .output()
            .ok()?;
        status.status.success().then_some(path)
    }

    /// Mid-playback frames of real decodes: `VideoToolbox` imports on the
    /// external-frame path, end to end.
    #[test]
    #[cfg(target_os = "macos")]
    fn gpu_export_playback_frames() {
        let output_dir = Path::new("/tmp/waterui_video_visual");
        fs::create_dir_all(output_dir).expect("video visual output directory must be created");
        let runtime = pollster::block_on(GpuRuntime::new())
            .expect("playback visuals require a working GPU runtime");

        let Some(sdr_clip) = encode_clip(
            "waterui_video_sdr.mp4",
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30:duration=1",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libx264",
            ],
        ) else {
            tracing::warn!("ffmpeg is not installed; skipping playback visuals");
            return;
        };
        export_playback_frame(
            &runtime,
            output_dir,
            &sdr_clip,
            "playback_bt709_sdr.after.png",
            15,
        );
        export_spherical_playback_visual(&runtime, output_dir, &sdr_clip);

        if let Some(hdr_clip) = encode_clip(
            "waterui_video_hdr_p010.mp4",
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30:duration=1,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc,format=yuv420p10le",
                "-c:v",
                "libx265",
                "-tag:v",
                "hvc1",
                "-movflags",
                "+write_colr",
            ],
        ) {
            export_playback_frame(
                &runtime,
                output_dir,
                &hdr_clip,
                "playback_bt2020_pq.after.png",
                15,
            );
        } else {
            tracing::warn!("ffmpeg could not encode the HDR clip; skipping it");
        }
    }

    /// Hand-built planes through the external-frame layer, exercising the
    /// colour mapping the presenter attaches to decoded frames.
    #[test]
    fn gpu_export_video_color_visuals() {
        let output_dir = Path::new("/tmp/waterui_video_visual");
        fs::create_dir_all(output_dir).expect("video visual output directory must be created");
        let runtime = pollster::block_on(GpuRuntime::new())
            .expect("video color visuals require a working GPU runtime");

        export_external_frame_visual(
            &runtime,
            output_dir,
            "nv12_bt709_sdr.after.png",
            DecodedPixelLayout::Nv12,
            VideoColorInfo::default(),
        );
        export_external_frame_visual(
            &runtime,
            output_dir,
            "p010_bt2020_pq_hdr10_to_sdr.after.png",
            DecodedPixelLayout::P010,
            VideoColorInfo {
                matrix: MatrixCoefficients::Bt2020NonConstantLuminance,
                primaries: ColorPrimaries::Bt2020,
                transfer: TransferFunction::Pq,
                range: ColorRange::Limited,
                content_light_level: Some(ContentLightLevel::new(1_000, 400)),
                dolby_vision: false,
            },
        );
        export_spherical_video_visual(&runtime, output_dir);
    }

    #[test]
    fn warp_uniform_encodes_spherical_viewport_and_surface() {
        let params = WarpParams {
            video_size: (3840, 2160),
            spherical: Some(SphericalState {
                yaw: Angle::degrees(90.0),
                pitch: Angle::degrees(-45.0),
                vertical_field_of_view: Angle::degrees(60.0),
                stereo_layout: SphericalStereoLayout::TopBottom,
            }),
        };
        let uniform = WarpUniform::resolve(params, 3840, 2160);

        assert!((uniform.yaw_radians - core::f32::consts::FRAC_PI_2).abs() < f32::EPSILON);
        assert!((uniform.pitch_radians + core::f32::consts::FRAC_PI_4).abs() < f32::EPSILON);
        assert!(
            (uniform.vertical_field_of_view_radians - core::f32::consts::FRAC_PI_3).abs()
                < f32::EPSILON
        );
        assert_eq!(uniform.stereo_layout, 1);
        assert_eq!(uniform.mode, WarpUniform::MODE_SPHERICAL);
        assert!((uniform.surface_aspect_ratio - 16.0 / 9.0).abs() < f32::EPSILON);
    }

    #[test]
    fn fill_crop_letterboxes_neither_axis() {
        // Wide surface over 16:9 video: crop top and bottom.
        let crop = fill_crop((1920, 1080), (2000, 500));
        assert!(crop[0].abs() < f32::EPSILON);
        assert!((crop[3] - 4.0 / 9.0).abs() < 1e-6);
        // Tall surface: crop left and right.
        let crop = fill_crop((1920, 1080), (500, 2000));
        assert!(crop[1].abs() < f32::EPSILON);
        assert!((crop[2] - 9.0 / 64.0).abs() < 1e-6);
    }

    #[test]
    fn engine_frame_color_maps_bt709_limited() {
        let color = engine_frame_color(VideoColorInfo::default())
            .expect("BT.709 limited is engine-representable");
        assert_eq!(color.matrix, YuvMatrix::Bt709);
        assert_eq!(color.range, YuvRange::Video);
        assert_eq!(color.primaries, Primaries::Bt709);
        assert_eq!(color.transfer, Transfer::Bt709);
    }

    #[test]
    fn engine_frame_color_maps_bt2020_pq() {
        let color = engine_frame_color(VideoColorInfo {
            matrix: MatrixCoefficients::Bt2020NonConstantLuminance,
            primaries: ColorPrimaries::Bt2020,
            transfer: TransferFunction::Pq,
            range: ColorRange::Limited,
            content_light_level: None,
            dolby_vision: false,
        })
        .expect("BT.2020 PQ is engine-representable");
        assert_eq!(color.matrix, YuvMatrix::Bt2020);
        assert_eq!(color.primaries, Primaries::Bt2020);
        assert_eq!(color.transfer, Transfer::Pq);
    }

    #[test]
    fn engine_frame_color_maps_hlg_with_nominal_peak() {
        let color = engine_frame_color(VideoColorInfo {
            transfer: TransferFunction::Hlg,
            ..VideoColorInfo::default()
        })
        .expect("HLG is engine-representable");
        assert_eq!(color.transfer, Transfer::Hlg);
        assert!(color.hlg_peak > 0.0 && color.hlg_peak.is_finite());
    }

    #[test]
    fn engine_frame_color_rejects_bt2020_constant_luminance() {
        assert!(
            engine_frame_color(VideoColorInfo {
                matrix: MatrixCoefficients::Bt2020ConstantLuminance,
                ..VideoColorInfo::default()
            })
            .is_none()
        );
    }

    #[test]
    fn stalled_audio_does_not_freeze_video_clock_at_zero() {
        let position = playback_clock_position(
            Some(Duration::ZERO),
            Duration::ZERO,
            Some(Duration::from_millis(250)),
            1.0,
        );
        assert_eq!(position, Duration::from_millis(250));
    }

    #[test]
    fn progressing_audio_remains_the_authoritative_clock() {
        let position = playback_clock_position(
            Some(Duration::from_millis(80)),
            Duration::ZERO,
            Some(Duration::from_millis(250)),
            1.0,
        );
        assert_eq!(position, Duration::from_millis(80));
    }

    #[test]
    fn vod_buffer_wait_uses_start_then_resume_thresholds() {
        let policy = PlaybackPolicy::vod_default();
        assert!(should_wait_for_vod_buffering(
            policy, true, true, false, 900
        ));
        assert!(!should_wait_for_vod_buffering(
            policy, true, true, false, 1300
        ));

        assert!(should_wait_for_vod_buffering(policy, true, true, true, 700));
        assert!(!should_wait_for_vod_buffering(
            policy, true, true, true, 900
        ));
    }

    #[test]
    fn vod_stall_buffering_only_applies_after_first_frame() {
        let policy = PlaybackPolicy::vod_default();
        assert!(!should_enter_vod_stall_buffering(
            policy, true, true, false, 50
        ));
        assert!(should_enter_vod_stall_buffering(
            policy, true, true, true, 150
        ));
        assert!(!should_enter_vod_stall_buffering(
            policy, true, true, true, 500
        ));
    }

    #[test]
    fn realtime_policy_bypasses_vod_buffer_thresholds() {
        let policy = PlaybackPolicy::live_default();
        assert!(!should_wait_for_vod_buffering(policy, true, true, false, 0));
        assert!(!should_enter_vod_stall_buffering(
            policy, true, true, true, 0
        ));
    }

    #[test]
    fn default_subtitle_track_prefers_forced_track() {
        let tracks = vec![
            SubtitleTrack::new("https://example.com/subs/en.vtt").language("en"),
            SubtitleTrack::new("https://example.com/subs/forced.vtt")
                .language("en")
                .forced(true),
        ];
        let runtime_tracks = runtime_sidecar_subtitle_tracks(&tracks);

        let selected =
            select_default_subtitle_track_index(&runtime_tracks).expect("track must be selected");
        assert_eq!(selected, 1);
    }

    #[test]
    fn explicit_subtitle_track_selection_rejects_out_of_range_index() {
        let tracks = vec![SubtitleTrack::new("https://example.com/subs/en.vtt").language("en")];
        let runtime_tracks = runtime_sidecar_subtitle_tracks(&tracks);

        let error = resolve_selected_subtitle_index(&runtime_tracks, SubtitleSelection::Track(7))
            .expect_err("out-of-range selection must fail");
        assert!(error.contains("out of range"));
    }

    #[test]
    fn segmented_subtitle_selection_preserves_combined_track_indices() {
        assert_eq!(
            segmented_subtitle_track_selection(0, SubtitleSelection::Auto),
            EngineSubtitleTrackSelection::Auto
        );
        assert_eq!(
            segmented_subtitle_track_selection(1, SubtitleSelection::Auto),
            EngineSubtitleTrackSelection::Off
        );
        assert_eq!(
            segmented_subtitle_track_selection(1, SubtitleSelection::Track(0)),
            EngineSubtitleTrackSelection::Off
        );
        assert_eq!(
            segmented_subtitle_track_selection(1, SubtitleSelection::Track(2)),
            EngineSubtitleTrackSelection::Track(1)
        );
    }

    #[test]
    fn subtitle_selection_cycles_auto_off_tracks_then_auto() {
        let tracks = vec![
            SubtitleTrack::new("https://example.com/subs/en.vtt").language("en"),
            SubtitleTrack::new("https://example.com/subs/es.vtt").language("es"),
        ];
        let labels = subtitle_track_info_labels(&runtime_subtitle_track_info(
            &runtime_sidecar_subtitle_tracks(&tracks),
        ));

        assert_eq!(
            next_subtitle_selection(&labels, SubtitleSelection::Auto).expect("cycle must succeed"),
            SubtitleSelection::Off
        );
        assert_eq!(
            next_subtitle_selection(&labels, SubtitleSelection::Off).expect("cycle must succeed"),
            SubtitleSelection::Track(0)
        );
        assert_eq!(
            next_subtitle_selection(&labels, SubtitleSelection::Track(0))
                .expect("cycle must succeed"),
            SubtitleSelection::Track(1)
        );
        assert_eq!(
            next_subtitle_selection(&labels, SubtitleSelection::Track(1))
                .expect("cycle must succeed"),
            SubtitleSelection::Auto
        );
    }

    #[test]
    fn audio_selection_cycles_auto_tracks_then_auto() {
        let labels = vec![String::from("English"), String::from("Commentary")];

        assert_eq!(
            next_audio_selection(&labels, AudioTrackSelection::Auto).expect("cycle must succeed"),
            AudioTrackSelection::Track(0)
        );
        assert_eq!(
            next_audio_selection(&labels, AudioTrackSelection::Track(0))
                .expect("cycle must succeed"),
            AudioTrackSelection::Track(1)
        );
        assert_eq!(
            next_audio_selection(&labels, AudioTrackSelection::Track(1))
                .expect("cycle must succeed"),
            AudioTrackSelection::Auto
        );
    }

    #[test]
    fn audio_selection_rejects_out_of_range_track() {
        let error = next_audio_selection(&[String::from("English")], AudioTrackSelection::Track(4))
            .expect_err("out-of-range selection must fail");

        assert!(error.contains("out of range"));
    }

    #[test]
    fn video_selection_cycles_auto_tracks_then_auto() {
        let labels = vec![String::from("1280×720"), String::from("3840×2160 HDR")];

        assert_eq!(
            next_video_selection(&labels, VideoTrackSelection::Auto).expect("cycle must succeed"),
            VideoTrackSelection::Track(0)
        );
        assert_eq!(
            next_video_selection(&labels, VideoTrackSelection::Track(0))
                .expect("cycle must succeed"),
            VideoTrackSelection::Track(1)
        );
        assert_eq!(
            next_video_selection(&labels, VideoTrackSelection::Track(1))
                .expect("cycle must succeed"),
            VideoTrackSelection::Auto
        );
    }

    #[test]
    fn video_selection_rejects_out_of_range_track() {
        let error =
            next_video_selection(&[String::from("1280×720")], VideoTrackSelection::Track(4))
                .expect_err("out-of-range selection must fail");

        assert!(error.contains("out of range"));
    }

    #[test]
    fn progress_for_position_clamps_to_duration() {
        let duration = Duration::from_secs(10);

        assert!((progress_for_position(duration, Duration::ZERO) - 0.0).abs() <= f64::EPSILON);
        assert!(
            (progress_for_position(duration, Duration::from_secs(5)) - 0.5).abs() <= f64::EPSILON
        );
        assert!(
            (progress_for_position(duration, Duration::from_secs(15)) - 1.0).abs() <= f64::EPSILON
        );
    }

    #[test]
    fn effective_audio_volume_respects_muted_and_ducked_states() {
        let volume = Volume::new(0.8);
        assert!((effective_audio_volume(volume, false, false) - 0.8).abs() <= f32::EPSILON);
        assert!((effective_audio_volume(volume, false, true) - 0.16).abs() <= f32::EPSILON);
        assert!((effective_audio_volume(volume, true, false) - 0.0).abs() <= f32::EPSILON);
        assert!((effective_audio_volume(volume, true, true) - 0.0).abs() <= f32::EPSILON);
    }

    #[test]
    fn live_catch_up_uses_hysteresis_around_the_manifest_target() {
        let tolerance = Duration::from_millis(500);
        assert!(
            (select_live_catch_up_rate(
                1.0,
                Duration::from_secs(8),
                Duration::from_secs(10),
                tolerance,
                0.97,
                1.03,
            ) - 1.03)
                .abs()
                <= f32::EPSILON
        );
        assert!(
            (select_live_catch_up_rate(
                1.03,
                Duration::from_millis(9_800),
                Duration::from_secs(10),
                tolerance,
                0.97,
                1.03,
            ) - 1.0)
                .abs()
                <= f32::EPSILON
        );
        assert!(
            (select_live_catch_up_rate(
                1.0,
                Duration::from_secs(12),
                Duration::from_secs(10),
                tolerance,
                0.97,
                1.03,
            ) - 0.97)
                .abs()
                <= f32::EPSILON
        );
    }

    fn poll_once<F: core::future::Future>(future: F) -> core::task::Poll<F::Output> {
        let mut future = core::pin::pin!(future);
        let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
        future.as_mut().poll(&mut cx)
    }

    #[test]
    fn first_frame_ledger_records_nothing_outside_capture() {
        use super::{Environment, FirstFrameLedger, Url};

        let url: Url = "file:///tmp/outside.mp4".parse().expect("valid URL");
        let ledger = FirstFrameLedger::new::<waterui_video::Video>(&Environment::new(), &url);
        assert!(ledger.owed.is_none());
    }

    #[test]
    fn first_frame_ledger_waits_for_first_frame_and_names_view_type() {
        use super::{ContentLedger, Environment, FirstFrameLedger, Url};

        let ledger = ContentLedger::new();
        let env = Environment::new().extending(ledger.clone());
        let video_url: Url = "file:///tmp/clip.mp4".parse().expect("valid URL");
        let player_url: Url = "file:///tmp/player.mp4".parse().expect("valid URL");

        let mut video_ledger = FirstFrameLedger::new::<waterui_video::Video>(&env, &video_url);
        let mut player_ledger =
            FirstFrameLedger::new::<waterui_video::VideoPlayer>(&env, &player_url);

        let outstanding = ledger.outstanding();
        assert_eq!(outstanding.len(), 2);
        assert_eq!(outstanding[0].view(), "Video");
        assert_eq!(outstanding[0].detail(), "file:///tmp/clip.mp4");
        assert_eq!(outstanding[1].view(), "VideoPlayer");
        assert_eq!(outstanding[1].detail(), "file:///tmp/player.mp4");
        assert!(poll_once(ledger.settled()).is_pending());

        video_ledger.fulfil();
        assert_eq!(ledger.outstanding().len(), 1);
        assert!(poll_once(ledger.settled()).is_pending());

        player_ledger.fulfil();
        assert!(matches!(
            poll_once(ledger.settled()),
            core::task::Poll::Ready(Ok(()))
        ));
    }

    #[test]
    fn first_frame_ledger_fails_naming_view_on_decode_error() {
        use super::{ContentLedger, Environment, FirstFrameLedger, Url};
        use waterui_capture::content_ledger::ContentError;

        let ledger = ContentLedger::new();
        let env = Environment::new().extending(ledger.clone());
        let url: Url = "file:///tmp/missing.mp4".parse().expect("valid URL");
        let mut first_frame = FirstFrameLedger::new::<waterui_video::VideoPlayer>(&env, &url);

        first_frame.fail("decoder failed: file not found");
        let result = poll_once(ledger.wait(
            Duration::from_secs(1),
            core::future::pending(),
            || core::future::ready(()),
        ));
        let core::task::Poll::Ready(Err(ContentError::Failed(failure))) = result else {
            panic!("a video decode failure must fail ContentLedger::wait: {result:?}");
        };
        assert_eq!(failure.view(), "VideoPlayer");
        assert_eq!(failure.detail(), "file:///tmp/missing.mp4");
        assert_eq!(
            failure.get_source().to_string(),
            "decoder failed: file not found"
        );
    }

    #[test]
    fn first_frame_ledger_fails_at_content_deadline_naming_view() {
        use super::{ContentLedger, Environment, FirstFrameLedger, Url};
        use waterui_capture::content_ledger::ContentError;

        let ledger = ContentLedger::new();
        let env = Environment::new().extending(ledger.clone());
        let url: Url = "file:///tmp/stalled.mp4".parse().expect("valid URL");
        let _first_frame = FirstFrameLedger::new::<waterui_video::Video>(&env, &url);

        let result = poll_once(ledger.wait(
            Duration::from_millis(50),
            core::future::ready(()),
            || core::future::ready(()),
        ));
        let core::task::Poll::Ready(Err(ContentError::Pending {
            outstanding,
            deadline,
        })) = result
        else {
            panic!("missing first frame must fail at the content deadline: {result:?}");
        };
        assert_eq!(deadline, Duration::from_millis(50));
        assert_eq!(outstanding.len(), 1);
        assert_eq!(outstanding[0].view(), "Video");
        assert_eq!(outstanding[0].detail(), "file:///tmp/stalled.mp4");
    }

    #[test]
    fn first_frame_ledger_releases_on_unmount_and_reowes_atomically_on_source_change() {
        use super::{ContentLedger, Environment, FirstFrameLedger, Signal, Url};
        use core::cell::Cell;

        let ledger = ContentLedger::new();
        let env = Environment::new().extending(ledger.clone());
        let first_url: Url = "file:///tmp/first.mp4".parse().expect("valid URL");
        let second_url: Url = "file:///tmp/second.mp4".parse().expect("valid URL");
        let mut first_frame = FirstFrameLedger::new::<waterui_video::Video>(&env, &first_url);

        // Watch pending count to verify switching sources never dips to zero.
        let saw_zero = Rc::new(Cell::new(false));
        let saw_zero_watch = Rc::clone(&saw_zero);
        let _guard = ledger.pending().watch(move |ctx| {
            if ctx.into_value() == 0 {
                saw_zero_watch.set(true);
            }
        });

        first_frame.reset_for_source(&second_url);
        assert!(
            !saw_zero.get(),
            "switching video source must register the new owed entry before dropping the old one"
        );
        let outstanding = ledger.outstanding();
        assert_eq!(outstanding.len(), 1);
        assert_eq!(outstanding[0].view(), "Video");
        assert_eq!(outstanding[0].detail(), "file:///tmp/second.mp4");

        // Unmounting before the first frame arrives drops the ledger entry cleanly.
        drop(first_frame);
        assert_eq!(ledger.outstanding(), []);
        assert!(matches!(
            poll_once(ledger.settled()),
            core::task::Poll::Ready(Ok(()))
        ));
    }

    struct NoopTask<T>(core::marker::PhantomData<T>);

    impl<T> core::future::Future for NoopTask<T> {
        type Output = T;
        fn poll(
            self: core::pin::Pin<&mut Self>,
            _cx: &mut core::task::Context<'_>,
        ) -> core::task::Poll<Self::Output> {
            core::task::Poll::Pending
        }
    }

    impl<T> executor_core::Task<T> for NoopTask<T> {
        fn poll_result(
            self: core::pin::Pin<&mut Self>,
            _cx: &mut core::task::Context<'_>,
        ) -> core::task::Poll<Result<T, Box<dyn core::any::Any + Send>>> {
            core::task::Poll::Pending
        }
    }

    struct NoopLocalExecutor;

    impl executor_core::LocalExecutor for NoopLocalExecutor {
        type Task<T: 'static> = NoopTask<T>;
        fn spawn_local<Fut>(&self, _fut: Fut) -> Self::Task<Fut::Output>
        where
            Fut: core::future::Future + 'static,
        {
            NoopTask(core::marker::PhantomData)
        }
    }

    #[test]
    fn pump_loop_does_not_retain_renderer_or_ledger_across_await() {
        use super::{
            AudioOutput, ContentLedger, Environment, FirstFrameLedger, NativeVideoConfig,
            PreparedPlayback, Url, VideoRenderer, VideoSurfaceConfig,
            new_picture_in_picture_host_id, prepare_playback, ui_update_channel,
        };
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Poll, Waker};
        use nami::Binding;
        use waterui_core::{AnyView, Native, View};
        use waterui_video::Video;

        let _ = executor_core::try_init_local_executor(NoopLocalExecutor);

        let ledger = ContentLedger::new();
        let env = Environment::new().extending(ledger.clone());
        let url: Url = "file:///tmp/pump-drop.mp4".parse().expect("valid URL");
        let native_config = *AnyView::new(View::body(waterui_video::video(url.clone()), &env))
            .downcast::<Option<Native<NativeVideoConfig>>>()
            .expect("Video::body produces Option<Native<NativeVideoConfig>>");
        let (playback, content_mode, projection) = native_config
            .expect("direct URL Video resolves to NativeVideoConfig")
            .into_inner()
            .into_parts();
        let PreparedPlayback {
            controller,
            source,
            subtitle_selection,
            audio_track_selection,
            video_track_selection,
            has_next,
            has_previous,
            volume,
            muted,
            playback_rate,
            preserve_pitch,
            playback_ui,
            playback_policy,
            ..
        } = prepare_playback(playback);
        let (ui_updates, _ui_receivers) = ui_update_channel();
        let first_frame_ledger = FirstFrameLedger::new::<Video>(&env, &url);
        let config = VideoSurfaceConfig {
            controller,
            playback: playback_ui,
            source,
            subtitle_selection,
            audio_track_selection,
            video_track_selection,
            has_next,
            has_previous,
            volume,
            muted,
            playback_rate,
            preserve_pitch,
            content_mode,
            projection,
            playback_policy,
            audio_output: AudioOutput::default(),
            skip_silence: Binding::bool(false),
            #[cfg(target_os = "android")]
            license_server: None,
            ui_updates,
            player: None,
            first_frame_ledger,
        };
        #[cfg(target_os = "android")]
        let renderer = {
            let (_bridge, receiver) = super::video_surface_channel();
            VideoRenderer::new(new_picture_in_picture_host_id(), config, receiver)
        };
        #[cfg(not(target_os = "android"))]
        let renderer = VideoRenderer::new(new_picture_in_picture_host_id(), config);
        let renderer = Rc::new(RefCell::new(renderer));
        let wake = renderer
            .borrow_mut()
            .pump_wake_receiver
            .take()
            .expect("pump wake receiver present");

        let mut pump = pin!(VideoRenderer::pump_loop(Rc::downgrade(&renderer), wake));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(pump.as_mut().poll(&mut cx), Poll::Pending));
        assert_eq!(
            Rc::strong_count(&renderer),
            1,
            "suspended pump loop must not hold a strong reference to VideoRenderer"
        );
        assert_eq!(ledger.outstanding().len(), 1);

        drop(renderer);
        assert_eq!(
            ledger.outstanding(),
            [],
            "dropping the view's VideoRenderer must release its owed ledger entry immediately"
        );
        assert!(matches!(pump.as_mut().poll(&mut cx), Poll::Ready(())));
    }
}
