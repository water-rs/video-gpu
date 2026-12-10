//! End-to-end semantic coverage for `WaterUI` video controls.

use std::{cell::RefCell, rc::Rc, time::Duration};

use waterui::Signal as _;
use waterui::View;
use waterui::ViewExt as _;
use waterui_testing::{
    Expectation, OffscreenApp, OffscreenSession, Role, Selector, SemanticApp, UiBuilder,
    WaitOptions, WaitResult,
};
use waterui_video::{
    MediaItem, PlaybackPhase, PlaybackSession, PlayerController, Playlist, Url, VideoEvent,
    VideoPlayer, video,
};

fn missing_video_url() -> Url {
    Url::from_file_path_str(format!(
        "{}/tests/fixtures/missing-video.mp4",
        env!("CARGO_MANIFEST_DIR")
    ))
}

fn tree_debug<R: OffscreenSession>(app: &mut SemanticApp<R>) -> String {
    let buttons = app
        .query()
        .role(Role::BUTTON)
        .all()
        .iter()
        .map(|node| {
            format!(
                "{:?}:{:?}:enabled={}",
                node.node().role(),
                node.node().label(),
                node.node().enabled(),
            )
        })
        .collect::<Vec<_>>();
    let sliders = app
        .query()
        .role(Role::SLIDER)
        .all()
        .iter()
        .map(|node| {
            format!(
                "{:?}:{:?}:value={:?}",
                node.node().role(),
                node.node().label(),
                node.node().value(),
            )
        })
        .collect::<Vec<_>>();
    let tree = app
        .tree()
        .nodes()
        .values()
        .map(|node| {
            format!(
                "{:?}:{:?}:value={:?}:enabled={}:children={:?}",
                node.role(),
                node.label(),
                node.value(),
                node.enabled(),
                node.children()
            )
        })
        .collect::<Vec<_>>();
    format!("buttons={buttons:?} sliders={sliders:?} tree={tree:?}")
}

fn raw_video_view() -> impl View {
    video(missing_video_url()).size(240.0, 160.0)
}

fn assert_initial_player_semantics<R: OffscreenSession>(app: &mut SemanticApp<R>) {
    for label in [
        "Play",
        "Mute",
        "Playback speed 1.0 times",
        "Disable pitch preservation",
        "Video quality automatic",
        "Subtitles automatic",
        "Rewind 10 seconds",
        "Forward 10 seconds",
    ] {
        app.query().role(Role::BUTTON).label(label).assert_exists();
    }
    #[cfg(any(target_os = "android", target_os = "ios", target_os = "macos"))]
    app.query()
        .role(Role::BUTTON)
        .label("Enter picture in picture")
        .assert_exists();
    app.query()
        .role(Role::IMAGE)
        .label("Video content")
        .assert_exists();
    assert_eq!(
        app.query().role(Role::SLIDER).all().len(),
        2,
        "video-player-controls-are-accessible-and-reactive: expected timeline and volume sliders"
    );
    app.query()
        .role(Role::BUTTON)
        .label("Previous")
        .assert_not_exists();
    app.query()
        .role(Role::BUTTON)
        .label("Next")
        .assert_not_exists();
}

fn assert_queue_navigation_reacts(app: &mut SemanticApp, controller: &PlayerController) {
    controller.add_item(MediaItem::from(missing_video_url()));
    assert!(
        app.wait_for(
            &[Expectation::exists(
                Selector::default().role(Role::BUTTON).label("Next"),
            )],
            WaitOptions::new(Duration::from_millis(200)),
        ) == WaitResult::Completed,
        "video-player-controls-are-accessible-and-reactive: next should appear after appending an item; {}",
        tree_debug(app)
    );
    controller
        .next()
        .expect("the appended playlist item must be navigable");
    assert_eq!(
        app.wait_for(
            &[Expectation::exists(
                Selector::default().role(Role::BUTTON).label("Previous"),
            )],
            WaitOptions::new(Duration::from_millis(200)),
        ),
        WaitResult::Completed,
        "video-player-controls-are-accessible-and-reactive: previous should appear after advancing; {}",
        tree_debug(app)
    );
    app.query()
        .role(Role::BUTTON)
        .label("Next")
        .assert_not_exists();
}

fn tap_and_assert_label<R: OffscreenSession>(
    app: &mut SemanticApp<R>,
    current: &str,
    updated: &str,
) {
    app.query().role(Role::BUTTON).label(current).tap();
    let expected = Expectation::exists(Selector::default().role(Role::BUTTON).label(updated));
    assert_eq!(
        app.wait_for(&[expected], WaitOptions::new(Duration::from_millis(200))),
        WaitResult::Completed,
        "video-player-controls-are-accessible-and-reactive: `{updated}` label should appear; {}",
        tree_debug(app)
    );
}

fn assert_non_transport_controls_react<R: OffscreenSession>(app: &mut SemanticApp<R>) {
    tap_and_assert_label(app, "Mute", "Unmute");
    tap_and_assert_label(app, "Playback speed 1.0 times", "Playback speed 1.5 times");
    tap_and_assert_label(
        app,
        "Disable pitch preservation",
        "Enable pitch preservation",
    );
    app.query().role(Role::SLIDER).label("Volume").increment();
}

#[waterui::test(raw_video_view)]
fn raw_video_exposes_default_accessibility_image(app: &mut SemanticApp) {
    assert_eq!(
        app.query().role(Role::IMAGE).all().len(),
        1,
        "raw-video-exposes-explicit-accessibility-image: expected exactly one image node"
    );
    app.query()
        .role(Role::IMAGE)
        .label("Video content")
        .assert_exists();
}

#[waterui::test(viewport = (480, 320))]
fn video_player_controls_are_accessible_and_reactive(ui: UiBuilder) {
    let mounted_controller = Rc::new(RefCell::new(None));
    let controller_for_view = Rc::clone(&mounted_controller);

    let mut app = ui.mount(move || {
        let session = PlaybackSession::new(Playlist::single(missing_video_url()));
        controller_for_view.replace(Some(session.controller()));
        VideoPlayer::new(session).size(420.0, 260.0)
    });
    let controller = mounted_controller
        .borrow()
        .clone()
        .expect("mounting the player must publish its controller to the test");

    assert_initial_player_semantics(&mut app);
    assert_queue_navigation_reacts(&mut app, &controller);
    tap_and_assert_label(&mut app, "Play", "Pause");
    assert_non_transport_controls_react(&mut app);
}

#[waterui::test(theme = waterui_testing::TestStyle::new(), viewport = (480, 320))]
fn self_drawn_player_controls_render_without_retrying_a_failed_source(ui: UiBuilder) {
    let decoder_errors = Rc::new(RefCell::new(Vec::new()));
    let decoder_errors_for_view = Rc::clone(&decoder_errors);
    let events = Rc::new(RefCell::new(Vec::new()));
    let events_for_view = Rc::clone(&events);
    let mounted_phase = Rc::new(RefCell::new(None));
    let phase_for_view = Rc::clone(&mounted_phase);
    let mut app: OffscreenApp = ui.mount_offscreen(move || {
        let session = PlaybackSession::new(Playlist::single(missing_video_url()));
        phase_for_view.replace(Some(session.controller().phase()));
        VideoPlayer::new(session)
            .on_event({
                let decoder_errors = Rc::clone(&decoder_errors_for_view);
                let events = Rc::clone(&events_for_view);
                move |event: VideoEvent| {
                    events.borrow_mut().push(format!("{event:?}"));
                    if let VideoEvent::Error { message } = event {
                        decoder_errors.borrow_mut().push(message);
                    }
                }
            })
            .size(420.0, 260.0)
    });

    assert_initial_player_semantics(&mut app);
    assert_non_transport_controls_react(&mut app);

    let captured = app.capture_snapshot("video", "video-player-controls", "after-interactions");
    assert_eq!(
        (captured.snapshot().width(), captured.snapshot().height()),
        (480, 320),
        "self-drawn player snapshot must preserve the configured viewport",
    );
    assert_eq!(
        decoder_errors.borrow().len(),
        1,
        "a failed source must emit once and remain failed across later render frames: {:?}",
        decoder_errors.borrow(),
    );

    let events = events.borrow();
    assert!(
        events
            .last()
            .is_some_and(|event| event.starts_with("Error")),
        "a failed player's last event must be the error, not a buffering or ready signal: {events:?}",
    );
    assert!(
        !events.iter().any(|event| event == "BufferingEnded"),
        "a failure must clear buffering without announcing that playback can continue: {events:?}",
    );
    let phase = mounted_phase
        .borrow()
        .clone()
        .expect("mounting the player must publish its phase to the test");
    assert_eq!(
        phase.snapshot(),
        PlaybackPhase::Failed,
        "a failed source must leave the phase failed"
    );
    assert!(
        !tree_debug(&mut app).contains("(Buffering)"),
        "a failed source must clear the buffering indicator: {}",
        tree_debug(&mut app)
    );
}
