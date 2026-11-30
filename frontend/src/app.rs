use crate::clipboard::ClipboardClient;
use crate::collection::{
    Collection, CollectionImportKind, CollectionJob, CollectionResult, CollectionWorker, GameEntry,
    Rating,
};
use crate::collection_view::{
    self, next_collection_index, screenshot_window, transition_progress, with_alpha, StageMotion,
};
use crate::config::Config;
use crate::emu::{Command, WorkerEvent, WorkerHandle};
use crate::filebrowser::{BrowseKind, BrowseResult, FileBrowser};
use crate::libretro::ffi;
use crate::libretro::hardware::RendererDecision;
use crate::libretro::host::{HostState, MessageKind};
use crate::libretro::input::PORTS;
use crate::libretro::loader::{state_path, CoreInfo};
use crate::memory_card::MemoryCardManager;
use crate::screenshot;
use crate::sdl_input::{ControllerEntry, NavAction, SdlState};
use crate::shader::{ShaderPreset, ShaderSettings, ShaderState};
use crate::splash::{self, SplashAudio};
use crate::theme::{self, Theme, UiTheme};
use crate::tv_ui::{controller_hint, tv_row};
use eframe::egui;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const COLLECTION_JUMP: i32 = 5;
const COLLECTION_SCREENSHOT_STRIP: usize = 5;
const COLLECTION_EDITOR_SCREENSHOT_STRIP: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Splash,
    Launcher,
    Game,
    Settings,
    Controller,
    MemoryCard,
    Collection,
    CollectionEdit,
    CollectionViewer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavContext {
    FileBrowser,
    MemoryCard,
    Settings,
    Collection,
    CollectionEdit,
    CollectionViewer,
    Overlay,
    Launcher,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsPane {
    Sidebar,
    Content,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShaderSliderControl {
    Bloom,
    Scanlines,
    Curvature,
    Mask,
    Vignette,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SettingsEntry {
    ResetAll,
    RestartCore,
    ReloadThemes,
    Theme(String),
    Option(String),
    OptionReset(String),
    ShaderPreset,
    ShaderSlider(ShaderSliderControl),
    ShaderReset,
    StretchToFill,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlayAction {
    Resume,
    Reset,
    SaveState,
    LoadState,
    TakeScreenshot,
    CopyScreenshot,
    SwapDisc,
    Settings,
    Controller,
    ToggleFullscreen,
    ToggleFps,
    QuitToLauncher,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LauncherItem {
    Play,
    BootBios,
    BrowseGame,
    GameCollection,
    AddBios,
    OpenBios,
    Controller,
    ControllerP2,
    RescanControllers,
    ControllerSettings,
    MemoryCardManager,
    ToggleSplash,
    ToggleFps,
    ToggleR3FastForward,
    ToggleStartupScreen,
    ToggleFullscreen,
    Settings,
    Quit,
}

impl LauncherItem {
    fn launcher_items() -> Vec<Self> {
        vec![
            Self::Play,
            Self::BootBios,
            Self::BrowseGame,
            Self::GameCollection,
            Self::AddBios,
            Self::OpenBios,
            Self::Controller,
            Self::ControllerP2,
            Self::RescanControllers,
            Self::ControllerSettings,
            Self::MemoryCardManager,
            Self::ToggleSplash,
            Self::ToggleFps,
            Self::ToggleR3FastForward,
            Self::ToggleStartupScreen,
            Self::ToggleFullscreen,
            Self::Settings,
            Self::Quit,
        ]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollectionFocus {
    AddGame,
    Showcase,
    Action(usize),
    Screenshot(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollectionAction {
    Launch,
    Screenshots,
    Edit,
}

const COLLECTION_ACTIONS: [CollectionAction; 3] = [
    CollectionAction::Launch,
    CollectionAction::Screenshots,
    CollectionAction::Edit,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollectionEditAction {
    ChooseBoxArt,
    RemoveBoxArt,
    UseScreenshotAsBoxArt,
    AddScreenshots,
    Save,
    Cancel,
}

#[derive(Clone, Debug)]
struct CollectionEditState {
    entry: GameEntry,
    focus: usize,
    screenshot_selected: usize,
}

#[derive(Clone, Debug)]
struct CollectionViewerState {
    entry_id: String,
    screenshot: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum BrowsePurpose {
    AddCollectionGame,
    CollectionBoxArt(String),
    CollectionScreenshot(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollectionDropTarget {
    BoxArt,
    Screenshots,
    Automatic,
}

struct Toast {
    text: String,
    kind: MessageKind,
    until: Instant,
}

/// Measures emulated frames per second from the worker's monotonic frame
/// counter. The core-reported rate in `HostState::fps()` is only a pacing
/// target, so it cannot tell us whether the emulator is actually keeping up.
#[derive(Default)]
struct FpsMeter {
    sample: Option<(Instant, u64)>,
    value: f64,
    has_value: bool,
}

impl FpsMeter {
    fn reset(&mut self) {
        self.sample = None;
        self.value = 0.0;
        self.has_value = false;
    }

    /// Drop the current timing baseline but keep the last measured value, so
    /// pause/menu transitions do not make the counter jump to zero.
    fn suspend(&mut self) {
        self.sample = None;
    }

    fn update(&mut self, frames: u64, now: Instant) {
        let Some((sample_at, sample_frames)) = self.sample else {
            self.sample = Some((now, frames));
            return;
        };
        let elapsed = now.saturating_duration_since(sample_at);
        if elapsed < Duration::from_millis(500) {
            return;
        }
        // A long UI/window stall would otherwise produce one bogus sample.
        if elapsed > Duration::from_secs(2) {
            self.sample = Some((now, frames));
            return;
        }
        let delta = frames.saturating_sub(sample_frames);
        let instant = delta as f64 / elapsed.as_secs_f64();
        self.value = if delta == 0 {
            0.0
        } else if self.value > 0.0 {
            self.value * 0.5 + instant * 0.5
        } else {
            instant
        };
        self.has_value = true;
        self.sample = Some((now, frames));
    }

    fn value(&self) -> f64 {
        self.value
    }

    fn display(&self) -> String {
        if self.has_value {
            format!("{:.1} FPS", self.value())
        } else {
            "-- FPS".to_string()
        }
    }
}

pub struct App {
    config: Config,
    host: Arc<HostState>,
    worker: WorkerHandle,
    core_info: Option<CoreInfo>,
    sdl: SdlState,

    screen: Screen,
    screen_stack: Vec<Screen>,
    launcher_focus: usize,
    game_path: Option<String>,
    game_title: String,
    loading_game: bool,
    last_error: Option<String>,

    paused: bool,
    paused_by_overlay: bool,
    overlay_open: bool,
    fast_forward_latched: bool,
    menu_selection: usize,
    disc_labels: Vec<String>,
    disc_index: usize,
    swap_disc_open: bool,
    swap_disc_focus: usize,
    settings_category: String,
    settings_search: String,
    settings_pane: SettingsPane,
    settings_sidebar_focus: usize,
    settings_content_focus: usize,
    memory_card: MemoryCardManager,
    collection: Collection,
    collection_worker: CollectionWorker,
    collection_selected: usize,
    collection_focus: CollectionFocus,
    collection_screenshot_selected: usize,
    collection_viewer: Option<CollectionViewerState>,
    collection_transition_started: Instant,
    collection_transition_direction: f32,
    collection_edit: Option<CollectionEditState>,
    collection_textures: HashMap<String, egui::TextureHandle>,
    collection_texture_pending: HashMap<String, u64>,
    collection_texture_failed: HashSet<String>,
    collection_texture_order: VecDeque<String>,
    collection_rating_textures: HashMap<Rating, egui::TextureHandle>,
    collection_screenshot_scan_requested: bool,
    collection_imports_pending: usize,
    collection_import_generation: HashMap<String, u64>,
    browse_purpose: Option<BrowsePurpose>,
    quick_slot: u32,
    fps: FpsMeter,
    shader: Arc<Mutex<ShaderState>>,
    clipboard: ClipboardClient,

    texture: Option<egui::TextureHandle>,
    texture_seq: u64,
    texture_size: [usize; 2],

    logo_texture: Option<egui::TextureHandle>,
    themes: Vec<Theme>,
    ui_theme: UiTheme,
    theme_error: Option<String>,
    splash_audio: Arc<Mutex<SplashAudio>>,
    splash_start: Instant,
    splash_duration: Duration,
    splash_fade_started: bool,

    toasts: Vec<Toast>,
    file_browser: Option<FileBrowser>,
    bios_files: Vec<(String, u64)>,

    port_devices: [Option<u32>; PORTS],
    p2_port_active: bool,
    keyboard_lockout: bool,
    fullscreen: bool,
    auto_start: bool,
    auto_boot_bios: bool,
    did_auto_start: bool,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        mut config: Config,
        host: Arc<HostState>,
        worker: WorkerHandle,
        auto_start: bool,
        auto_boot_bios: bool,
        splash_override: Option<bool>,
    ) -> anyhow::Result<Self> {
        host.video.set_context(cc.egui_ctx.clone());

        let (themes, theme_error) = theme::load_catalog();
        let selected_index = themes
            .iter()
            .position(|theme| theme.name == config.theme)
            .unwrap_or(0);
        if themes[selected_index].name != config.theme {
            config.theme = themes[selected_index].name.clone();
            let _ = config.save();
        }
        let ui_theme = themes[selected_index].apply(&cc.egui_ctx);

        let logo_texture = match splash::logo_image() {
            Ok(image) => Some(cc.egui_ctx.load_texture(
                "tsunderestation-logo",
                image,
                egui::TextureOptions::LINEAR,
            )),
            Err(e) => {
                log::warn!("Could not decode the embedded logo: {e:#}");
                None
            }
        };

        let show_splash = splash_override.unwrap_or(config.show_splash);
        let splash_audio = if show_splash {
            match SplashAudio::decode_motif() {
                Ok(audio) => audio,
                Err(e) => {
                    log::warn!("Could not decode the splash motif: {e:#}");
                    SplashAudio::empty()
                }
            }
        } else {
            SplashAudio::empty()
        };
        let splash_audio = Arc::new(Mutex::new(splash_audio));

        let sdl = SdlState::new(
            host.audio.clone(),
            &config.controller_guid,
            &config.controller_guid_p2,
            splash_audio.clone(),
        )?;
        if !sdl.player_guid(0).is_empty() && sdl.player_guid(0) != config.controller_guid {
            config.controller_guid = sdl.player_guid(0).to_string();
            let _ = config.save();
        }

        let fullscreen = config.fullscreen;

        let port_devices = [config.port1_device, config.port2_device];
        let splash_seconds = config.splash_seconds;
        let memory_card = MemoryCardManager::new(
            config.save_dir.clone(),
            config.memory_card_source_dir.clone(),
        );
        let collection_root = crate::config::collection_dir();
        let collection = match Collection::load(collection_root.clone()) {
            Ok(collection) => collection,
            Err(error) => {
                log::warn!("Could not load the game collection: {error:#}");
                Collection::empty(collection_root.clone())
            }
        };
        let collection_worker = CollectionWorker::spawn(collection_root);
        let collection_empty = collection.entries().is_empty();
        let initial_screen = if show_splash {
            Screen::Splash
        } else if config.startup_screen == "collection" {
            Screen::Collection
        } else {
            Screen::Launcher
        };
        let mut app = Self {
            config,
            host,
            worker,
            core_info: None,
            sdl,
            screen: initial_screen,
            screen_stack: Vec::new(),
            launcher_focus: 0,
            game_path: None,
            game_title: String::new(),
            loading_game: false,
            last_error: None,
            paused: false,
            paused_by_overlay: false,
            overlay_open: false,
            fast_forward_latched: false,
            menu_selection: 0,
            disc_labels: Vec::new(),
            disc_index: 0,
            swap_disc_open: false,
            swap_disc_focus: 0,
            settings_category: String::new(),
            settings_search: String::new(),
            settings_pane: SettingsPane::Sidebar,
            settings_sidebar_focus: 0,
            settings_content_focus: 0,
            memory_card,
            collection,
            collection_worker,
            collection_selected: 0,
            collection_focus: if collection_empty {
                CollectionFocus::AddGame
            } else {
                CollectionFocus::Showcase
            },
            collection_screenshot_selected: 0,
            collection_viewer: None,
            collection_transition_started: Instant::now(),
            collection_transition_direction: 1.0,
            collection_edit: None,
            collection_textures: HashMap::new(),
            collection_texture_pending: HashMap::new(),
            collection_texture_failed: HashSet::new(),
            collection_texture_order: VecDeque::new(),
            collection_rating_textures: HashMap::new(),
            collection_screenshot_scan_requested: false,
            collection_imports_pending: 0,
            collection_import_generation: HashMap::new(),
            browse_purpose: None,
            quick_slot: 0,
            fps: FpsMeter::default(),
            shader: Arc::new(Mutex::new(ShaderState::default())),
            clipboard: ClipboardClient::default(),
            texture: None,
            texture_seq: 0,
            texture_size: [0, 0],
            logo_texture,
            themes,
            ui_theme,
            theme_error,
            splash_audio,
            splash_start: Instant::now(),
            splash_duration: Duration::from_secs_f32(splash_seconds.clamp(1.0, 30.0)),
            splash_fade_started: false,
            toasts: Vec::new(),
            file_browser: None,
            bios_files: Vec::new(),
            port_devices,
            p2_port_active: false,
            keyboard_lockout: false,
            fullscreen,
            auto_start,
            auto_boot_bios,
            did_auto_start: false,
        };
        if initial_screen == Screen::Collection {
            app.request_collection_screenshot_scan();
        }
        app.refresh_bios_files();
        if fullscreen {
            cc.egui_ctx
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
        }
        Ok(app)
    }

    fn process_worker_events(&mut self) {
        let events = self.worker.try_recv_events();
        for event in events {
            match event {
                WorkerEvent::Ready(info) => {
                    self.resolve_port_devices(&info);
                    self.core_info = Some(info);
                    self.last_error = None;
                    self.maybe_auto_start();
                }
                WorkerEvent::Booted { title, path } => {
                    self.game_title = title;
                    if path.is_empty() {
                        self.game_path = None;
                    } else {
                        self.game_path = Some(path.clone());
                        self.config.last_game = path.clone();
                        self.config.add_recent(Path::new(&path));
                        let _ = self.config.save();
                        if let Err(error) = self.collection.record_played(Path::new(&path)) {
                            log::warn!("Could not record game in collection: {error:#}");
                        } else {
                            // A previous scan may have taken its snapshot before
                            // this game existed. Scan again when the collection
                            // is next opened.
                            self.collection_screenshot_scan_requested = false;
                        }
                    }
                    self.file_browser = None;
                    self.browse_purpose = None;
                    self.collection_edit = None;
                    self.collection_viewer = None;
                    self.clear_collection_textures();
                    self.loading_game = false;
                    self.last_error = None;
                    self.screen = Screen::Game;
                    self.screen_stack.clear();
                    self.fast_forward_latched = false;
                    self.fps.reset();
                    self.apply_player2_port();
                    self.overlay_open = false;
                    self.disc_labels.clear();
                    self.disc_index = 0;
                    self.swap_disc_open = false;
                    self.paused = false;
                    self.host.input.clear();
                    self.sdl
                        .suppress_input_until_release(Duration::from_millis(1000));
                    self.texture = None;
                    self.texture_seq = 0;
                    self.texture_size = [0, 0];
                    self.host
                        .fast_forward
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                    self.worker.send(Command::Pause(false));
                }
                WorkerEvent::Unloaded => {
                    self.clear_collection_textures();
                    self.screen = Screen::Launcher;
                    self.fast_forward_latched = false;
                    self.launcher_focus = 0;
                    self.fps.reset();
                    self.game_path = None;
                    self.loading_game = false;
                    self.overlay_open = false;
                    self.paused = false;
                    self.paused_by_overlay = false;
                    self.screen_stack.clear();
                    self.disc_labels.clear();
                    self.disc_index = 0;
                    self.swap_disc_open = false;
                    self.host.input.clear();
                    self.sdl
                        .suppress_input_until_release(Duration::from_millis(1000));
                    self.keyboard_lockout = true;
                    self.p2_port_active = false;
                    self.host
                        .fast_forward
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                    self.texture = None;
                    self.texture_seq = 0;
                    self.texture_size = [0, 0];
                }
                WorkerEvent::StateSaved(slot) => {
                    self.push_toast(format!("Saved state slot {slot}"), MessageKind::Info, 2.0);
                }
                WorkerEvent::StateLoaded(slot) => {
                    self.push_toast(format!("Loaded state slot {slot}"), MessageKind::Info, 2.0);
                }
                WorkerEvent::DiscInfo { labels, current } => {
                    self.disc_index = if labels.is_empty() {
                        0
                    } else {
                        current.min(labels.len() - 1)
                    };
                    self.disc_labels = labels;
                    if self.disc_labels.len() <= 1 {
                        self.swap_disc_open = false;
                    }
                    self.swap_disc_focus = self
                        .swap_disc_focus
                        .min(self.disc_labels.len().saturating_sub(1));
                }
                WorkerEvent::Error(message) => {
                    self.loading_game = false;
                    self.last_error = Some(message.clone());
                    self.push_toast(message, MessageKind::Error, 6.0);
                }
                WorkerEvent::Stopped => {
                    self.loading_game = false;
                }
            }
        }
    }

    fn maybe_auto_start(&mut self) {
        if self.screen == Screen::Splash || self.did_auto_start || self.core_info.is_none() {
            return;
        }
        self.did_auto_start = true;
        if self.auto_boot_bios {
            self.start_bios();
        } else if self.auto_start {
            self.start_game();
        }
    }

    fn finish_splash(&mut self) {
        if self.screen != Screen::Splash {
            return;
        }
        if let Ok(mut audio) = self.splash_audio.lock() {
            audio.stop();
        }
        // Consume the press that dismissed the splash until it is released so
        // it cannot activate a launcher row on the next frame.
        self.host.input.clear();
        self.sdl
            .suppress_input_until_release(Duration::from_millis(1000));
        self.keyboard_lockout = true;
        self.screen = if self.config.startup_screen == "collection" {
            Screen::Collection
        } else {
            Screen::Launcher
        };
        if self.screen == Screen::Collection {
            self.request_collection_screenshot_scan();
        }
        self.maybe_auto_start();
    }

    fn handle_splash(&mut self, ctx: &egui::Context) -> bool {
        if self.screen != Screen::Splash {
            return false;
        }
        let elapsed = self.splash_start.elapsed();
        let fade_len = Duration::from_millis(600);
        if !self.splash_fade_started && elapsed + fade_len >= self.splash_duration {
            if let Ok(mut audio) = self.splash_audio.lock() {
                audio.fade_out(fade_len);
            }
            self.splash_fade_started = true;
        }

        let key = ctx.input(|i| {
            i.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key {
                        pressed: true,
                        repeat: false,
                        ..
                    }
                )
            })
        });
        let click = ctx.input(|i| i.pointer.any_click());
        let controller = self.sdl.take_activity();
        if elapsed >= self.splash_duration || key || click || controller {
            self.finish_splash();
            return true;
        }
        false
    }

    fn splash(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::no_frame().show(ui, |ui| {
            let rect = ui.max_rect();
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::ZERO, self.ui_theme.background);

            let elapsed = self.splash_start.elapsed().as_secs_f32();
            let total = self.splash_duration.as_secs_f32().max(0.1);
            let fade_in = (elapsed / 0.35).clamp(0.0, 1.0);
            let fade_out = ((total - elapsed) / 0.6).clamp(0.0, 1.0);
            let alpha = fade_in.min(fade_out);

            if let Some(texture) = &self.logo_texture {
                let side = rect.width().min(rect.height()) * 0.72;
                let image_rect = egui::Rect::from_center_size(
                    rect.center() - egui::vec2(0.0, 14.0),
                    egui::vec2(side, side),
                );
                let tint = egui::Color32::from_white_alpha((alpha * 255.0) as u8);
                ui.painter().image(
                    texture.id(),
                    image_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    tint,
                );
            } else {
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "TsundereStation",
                    egui::FontId::proportional(42.0),
                    self.ui_theme.text.gamma_multiply(alpha),
                );
            }

            let hint = self.ui_theme.muted.gamma_multiply(alpha);
            ui.painter().text(
                rect.center_bottom() - egui::vec2(0.0, 46.0),
                egui::Align2::CENTER_BOTTOM,
                "Press any key or button to skip",
                egui::FontId::proportional(18.0),
                hint,
            );

            let progress = (elapsed / total).clamp(0.0, 1.0);
            let bar = egui::Rect::from_min_size(
                egui::pos2(rect.center().x - 200.0, rect.bottom() - 28.0),
                egui::vec2(400.0, 4.0),
            );
            ui.painter()
                .rect_filled(bar, egui::CornerRadius::same(2), self.ui_theme.surface2);
            let fill = egui::Rect::from_min_size(
                bar.min,
                egui::vec2(bar.width() * progress, bar.height()),
            );
            ui.painter()
                .rect_filled(fill, egui::CornerRadius::same(2), self.ui_theme.accent);
        });
    }

    fn resolve_port_devices(&mut self, info: &CoreInfo) {
        let mut changed = false;
        for port in 0..PORTS {
            let Some(port_info) = info.ports.get(port) else {
                self.port_devices[port] = None;
                continue;
            };
            let configured = if port == 0 {
                self.config.port1_device
            } else {
                self.config.port2_device
            };
            let Some(id) = choose_port_device(&port_info.types, configured) else {
                continue;
            };
            if self.port_devices[port] != Some(id) {
                self.port_devices[port] = Some(id);
                changed = true;
            }
            if port == 0 {
                self.config.port1_device = Some(id);
            } else {
                self.config.port2_device = Some(id);
            }
        }
        if changed {
            let _ = self.config.save();
        }
    }

    fn ensure_player2_device(&mut self) {
        if self.port_devices[1].is_none() {
            if let Some(info) = self.core_info.clone() {
                self.resolve_port_devices(&info);
            }
        }
    }

    /// Tell the core whether the second controller port should be enabled.
    /// Keeping it disabled until a Player 2 pad is assigned avoids games
    /// detecting a phantom second player.
    fn sync_player2_port(&mut self) {
        if self.screen != Screen::Game {
            return;
        }
        let present = self.sdl.player_instance(1).is_some();
        let device = if present { self.port_devices[1] } else { None };
        let should_be_active = device.is_some();
        if should_be_active == self.p2_port_active {
            return;
        }
        self.worker.send(Command::SetPortDevice(
            1,
            device.unwrap_or(ffi::RETRO_DEVICE_NONE),
        ));
        self.p2_port_active = should_be_active;
    }

    /// Re-apply the Player 2 port state after a game has booted. This covers
    /// cores that apply controller-port changes only after loading content.
    fn apply_player2_port(&mut self) {
        if self.screen != Screen::Game {
            return;
        }
        let device = if self.sdl.player_instance(1).is_some() {
            self.port_devices[1]
        } else {
            None
        };
        self.worker.send(Command::SetPortDevice(
            1,
            device.unwrap_or(ffi::RETRO_DEVICE_NONE),
        ));
        self.p2_port_active = device.is_some();
    }

    fn refresh_bios_files(&mut self) {
        self.bios_files.clear();
        let Ok(read) = std::fs::read_dir(&self.config.bios_dir) else {
            return;
        };
        for entry in read.flatten() {
            let path = entry.path();
            let is_bios = path
                .extension()
                .map(|e| {
                    let e = e.to_string_lossy();
                    e.eq_ignore_ascii_case("bin")
                        || e.eq_ignore_ascii_case("rom")
                        || e.eq_ignore_ascii_case("img")
                })
                .unwrap_or(false);
            if !is_bios {
                continue;
            }
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let name = entry.file_name().to_string_lossy().to_string();
            self.bios_files.push((name, size));
        }
        self.bios_files.sort_by(|a, b| a.0.cmp(&b.0));
    }

    fn push_toast(&mut self, text: String, kind: MessageKind, seconds: f32) {
        let until = Instant::now() + Duration::from_secs_f32(seconds.max(0.5));
        self.toasts.push(Toast { text, kind, until });
        if self.toasts.len() > 8 {
            self.toasts.remove(0);
        }
    }

    fn process_host_messages(&mut self) {
        let now = Instant::now();
        for message in self.host.take_messages() {
            let until = message.created + message.ttl;
            if until > now {
                self.toasts.push(Toast {
                    text: message.text,
                    kind: message.kind,
                    until,
                });
            }
        }
        self.toasts.retain(|t| t.until > now);
        if self.toasts.len() > 8 {
            let excess = self.toasts.len() - 8;
            self.toasts.drain(0..excess);
        }
    }

    fn ui_input_locked(&mut self, ctx: &egui::Context) -> bool {
        if !self.keyboard_lockout {
            return false;
        }
        let any_key_down = ctx.input(|i| !i.keys_down.is_empty());
        if any_key_down {
            return true;
        }
        self.keyboard_lockout = false;
        false
    }

    fn update_measured_fps(&mut self) {
        if self.screen != Screen::Game || self.paused || !self.config.show_fps {
            self.fps.suspend();
            return;
        }
        self.fps.update(self.host.emulated_frames(), Instant::now());
    }

    fn poll_sdl(&mut self, ctx: &egui::Context) {
        let menu = self.sdl.poll(&self.host, &self.config);
        let fast_forward_pressed = self.sdl.take_fast_forward_pressed();
        let p1_guid = self.sdl.player_guid(0).to_string();
        let p2_guid = self.sdl.player_guid(1).to_string();
        let mut dirty = false;
        if !p1_guid.is_empty() && p1_guid != self.config.controller_guid {
            self.config.controller_guid = p1_guid;
            dirty = true;
        }
        if p2_guid != self.config.controller_guid_p2 {
            self.config.controller_guid_p2 = p2_guid;
            dirty = true;
        }
        if dirty {
            let _ = self.config.save();
        }
        self.sync_player2_port();
        if menu {
            if self.file_browser.is_some() {
                self.file_browser = None;
                self.browse_purpose = None;
            } else if self.screen == Screen::MemoryCard && self.memory_card.close_file_browser() {
                // Guide closes the Memory Card Manager's nested picker without
                // leaving the page.
            } else {
                match self.screen {
                    Screen::Settings | Screen::MemoryCard | Screen::Collection => self.back_page(),
                    Screen::CollectionEdit | Screen::CollectionViewer => {
                        self.collection_edit = None;
                        self.collection_viewer = None;
                        self.back_page();
                    }
                    Screen::Controller => {}
                    Screen::Game => self.toggle_overlay(),
                    _ => {}
                }
            }
        }
        if fast_forward_pressed && self.screen == Screen::Game {
            self.fast_forward_latched = !self.fast_forward_latched;
            self.push_toast(
                if self.fast_forward_latched {
                    "Fast-forward on"
                } else {
                    "Fast-forward off"
                }
                .into(),
                MessageKind::Info,
                2.0,
            );
        }

        if self.overlay_open && !self.paused && self.screen == Screen::Game {
            // When the game keeps running behind the menu, do not let menu
            // navigation leak into either emulated pad. While paused we leave
            // the snapshots live so the diagnostics can show them.
            self.host.input.clear();
        }
        let nav_context = if self.file_browser.is_some() {
            Some(NavContext::FileBrowser)
        } else {
            match self.screen {
                Screen::Settings => Some(NavContext::Settings),
                Screen::MemoryCard => Some(NavContext::MemoryCard),
                Screen::Collection => Some(NavContext::Collection),
                Screen::CollectionEdit => Some(NavContext::CollectionEdit),
                Screen::CollectionViewer => Some(NavContext::CollectionViewer),
                Screen::Game if self.overlay_open => Some(NavContext::Overlay),
                Screen::Launcher => Some(NavContext::Launcher),
                _ => None,
            }
        };
        for nav in self.sdl.poll_menu_nav(nav_context.is_some()) {
            match nav_context {
                Some(NavContext::FileBrowser) => self.handle_file_browser_nav(nav),
                Some(NavContext::MemoryCard) => {
                    if self.memory_card.navigate(nav) {
                        self.back_page();
                    }
                }
                Some(NavContext::Settings) => self.handle_settings_nav(nav, ctx),
                Some(NavContext::Collection) => self.handle_collection_nav(nav, ctx),
                Some(NavContext::CollectionEdit) => self.handle_collection_edit_nav(nav, ctx),
                Some(NavContext::CollectionViewer) => self.handle_collection_viewer_nav(nav),
                Some(NavContext::Overlay) => self.handle_overlay_nav(nav, ctx),
                Some(NavContext::Launcher) => self.handle_launcher_nav(nav, ctx),
                None => {}
            }
        }
    }

    fn handle_frontend_keys(&mut self, ctx: &egui::Context) {
        if self.file_browser.is_some() {
            if let Some(nav) = key_to_nav(ctx) {
                self.handle_file_browser_nav(nav);
            }
            return;
        }
        match self.screen {
            Screen::MemoryCard => {
                if !ctx.egui_wants_keyboard_input() {
                    if let Some(nav) = key_to_nav(ctx) {
                        if self.memory_card.navigate(nav) {
                            self.back_page();
                            consume_escape(ctx);
                        }
                    }
                }
            }
            Screen::Settings => {
                if !ctx.egui_wants_keyboard_input() {
                    if let Some(nav) = key_to_nav(ctx) {
                        self.handle_settings_nav(nav, ctx);
                    }
                    if self.screen != Screen::Settings {
                        consume_escape(ctx);
                    }
                }
            }
            Screen::Controller => {
                if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                    self.back_page();
                    consume_escape(ctx);
                }
            }
            Screen::Collection => {
                if !ctx.egui_wants_keyboard_input() {
                    if let Some(nav) = key_to_nav(ctx) {
                        self.handle_collection_nav(nav, ctx);
                    }
                    if self.screen != Screen::Collection {
                        consume_escape(ctx);
                    }
                }
            }
            Screen::CollectionEdit => {
                if !ctx.egui_wants_keyboard_input() {
                    if let Some(nav) = key_to_nav(ctx) {
                        self.handle_collection_edit_nav(nav, ctx);
                    }
                    if self.screen != Screen::CollectionEdit {
                        consume_escape(ctx);
                    }
                }
            }
            Screen::CollectionViewer => {
                if !ctx.egui_wants_keyboard_input() {
                    if let Some(nav) = key_to_nav(ctx) {
                        self.handle_collection_viewer_nav(nav);
                    }
                    if self.screen != Screen::CollectionViewer {
                        consume_escape(ctx);
                    }
                }
            }
            Screen::Launcher => {
                if !ctx.egui_wants_keyboard_input() {
                    if let Some(nav) = key_to_nav(ctx) {
                        self.handle_launcher_nav(nav, ctx);
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_file_browser_nav(&mut self, nav: NavAction) {
        let mut result = None;
        let mut kind = None;
        if let Some(browser) = self.file_browser.as_mut() {
            kind = Some(browser.kind);
            result = browser.navigate(nav);
        }
        if let Some(result) = result {
            self.file_browser = None;
            if let Some(kind) = kind {
                self.apply_browse_result(result, kind);
            }
        }
    }

    fn overlay_actions(&self) -> Vec<(OverlayAction, String)> {
        let mut actions = vec![
            (OverlayAction::Resume, "Resume".to_string()),
            (OverlayAction::Reset, "Reset console".to_string()),
            (
                OverlayAction::SaveState,
                format!("Save state (slot {})", self.quick_slot),
            ),
            (
                OverlayAction::LoadState,
                format!("Load state (slot {})", self.quick_slot),
            ),
            (
                OverlayAction::TakeScreenshot,
                "Take screenshot (F12)".to_string(),
            ),
            (
                OverlayAction::CopyScreenshot,
                "Copy screenshot to clipboard".to_string(),
            ),
        ];
        if self.disc_labels.len() > 1 {
            let current = self
                .disc_index
                .saturating_add(1)
                .min(self.disc_labels.len());
            actions.push((
                OverlayAction::SwapDisc,
                format!("Swap disc… ({current}/{})", self.disc_labels.len()),
            ));
        }
        actions.extend([
            (OverlayAction::Settings, "Settings…".to_string()),
            (OverlayAction::Controller, "Controller…".to_string()),
            (
                OverlayAction::ToggleFullscreen,
                "Toggle fullscreen (F11)".to_string(),
            ),
            (
                OverlayAction::ToggleFps,
                if self.config.show_fps {
                    "Hide FPS display (F3)".to_string()
                } else {
                    "Show FPS display (F3)".to_string()
                },
            ),
            (
                OverlayAction::QuitToLauncher,
                "Quit to launcher".to_string(),
            ),
            (OverlayAction::Quit, "Quit TsundereStation".to_string()),
        ]);
        actions
    }

    fn handle_overlay_nav(&mut self, nav: NavAction, ctx: &egui::Context) {
        if self.swap_disc_open {
            let count = self.disc_labels.len();
            if count == 0 {
                self.swap_disc_open = false;
                return;
            }
            match nav {
                NavAction::Up => {
                    self.swap_disc_focus = (self.swap_disc_focus + count - 1) % count;
                }
                NavAction::Down => {
                    self.swap_disc_focus = (self.swap_disc_focus + 1) % count;
                }
                NavAction::Confirm => self.request_swap_disc(self.swap_disc_focus),
                NavAction::Cancel => self.swap_disc_open = false,
                NavAction::Left
                | NavAction::Right
                | NavAction::PrevTab
                | NavAction::NextTab
                | NavAction::Edit => {}
            }
            return;
        }

        let actions = self.overlay_actions();
        if actions.is_empty() {
            return;
        }
        if self.menu_selection >= actions.len() {
            self.menu_selection = 0;
        }
        match nav {
            NavAction::Up => {
                self.menu_selection = (self.menu_selection + actions.len() - 1) % actions.len();
            }
            NavAction::Down => {
                self.menu_selection = (self.menu_selection + 1) % actions.len();
            }
            NavAction::Left => {
                self.quick_slot = (self.quick_slot + 9) % 10;
            }
            NavAction::Right => {
                self.quick_slot = (self.quick_slot + 1) % 10;
            }
            NavAction::Cancel => self.close_overlay(),
            NavAction::PrevTab | NavAction::NextTab | NavAction::Edit => {}
            NavAction::Confirm => {
                let action = actions[self.menu_selection].0;
                self.activate_overlay_action(action, ctx);
            }
        }
    }

    fn activate_overlay_action(&mut self, action: OverlayAction, ctx: &egui::Context) {
        match action {
            OverlayAction::Resume => self.close_overlay(),
            OverlayAction::Reset => {
                self.worker.send(Command::Reset);
                self.close_overlay();
            }
            OverlayAction::SaveState => self.worker.send(Command::SaveState(self.quick_slot)),
            OverlayAction::LoadState => self.worker.send(Command::LoadState(self.quick_slot)),
            OverlayAction::TakeScreenshot => self.take_screenshot(),
            OverlayAction::CopyScreenshot => self.copy_screenshot(),
            OverlayAction::SwapDisc => self.open_swap_disc_picker(),
            OverlayAction::Settings => self.open_settings(),
            OverlayAction::Controller => self.open_controller(),
            OverlayAction::ToggleFullscreen => self.toggle_fullscreen(ctx),
            OverlayAction::ToggleFps => self.toggle_fps_display(true),
            OverlayAction::QuitToLauncher => self.quit_to_launcher(),
            OverlayAction::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
    }

    fn open_swap_disc_picker(&mut self) {
        if self.disc_labels.len() <= 1 {
            return;
        }
        self.swap_disc_focus = self.disc_index.min(self.disc_labels.len() - 1);
        self.swap_disc_open = true;
    }

    fn request_swap_disc(&mut self, index: usize) {
        self.swap_disc_open = false;
        if index >= self.disc_labels.len() {
            return;
        }
        if index == self.disc_index {
            return;
        }
        self.worker.send(Command::SwapDisc(index));
        self.push_toast(
            format!("Inserting disc {}…", index + 1),
            MessageKind::Info,
            2.0,
        );
    }

    fn swap_disc_window(&mut self, ctx: &egui::Context) {
        if !self.swap_disc_open {
            return;
        }
        let labels = self.disc_labels.clone();
        if labels.len() <= 1 {
            self.swap_disc_open = false;
            return;
        }
        let current = self.disc_index.min(labels.len() - 1);
        let mut focus = self.swap_disc_focus.min(labels.len() - 1);
        let mut open = true;
        let mut close = false;
        let mut pick = None;
        let window_frame = theme::window_frame(&ctx.global_style(), &self.ui_theme);

        egui::Window::new("Select disc")
            .id(egui::Id::new("disc-picker"))
            .open(&mut open)
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .frame(window_frame)
            .show(ctx, |ui| {
                if theme::window_header(ui, "Select disc", &self.ui_theme) {
                    close = true;
                }
                theme::window_body(ui, |ui| {
                    ui.set_min_width(620.0);
                    ui.weak(format!(
                        "Current disc: {} — {}",
                        current + 1,
                        labels[current]
                    ));
                    ui.separator();
                    for (index, label) in labels.iter().enumerate() {
                        let selected = focus == index;
                        let text = if index == current {
                            format!("{label}  (current)")
                        } else {
                            label.clone()
                        };
                        let response =
                            tv_row(ui, selected, &text, &self.ui_theme, ("disc-picker", index));
                        if response.clicked() {
                            focus = index;
                            pick = Some(index);
                        }
                        if selected {
                            response.scroll_to_me(Some(egui::Align::Center));
                        }
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        if ui.button("Insert disc").clicked() {
                            pick = Some(focus);
                        }
                    });
                    controller_hint(
                        ui,
                        "D-pad / left stick: choose  ·  Cross: insert  ·  Circle/PS: cancel",
                        &self.ui_theme,
                    );
                });
            });

        self.swap_disc_focus = focus;
        if close || pick.is_some() {
            self.swap_disc_open = false;
        }
        if let Some(index) = pick {
            self.request_swap_disc(index);
        }
    }

    fn take_screenshot(&mut self) {
        let Some((frame, _)) = self.host.video.latest() else {
            self.push_toast(
                "No video frame is available yet".into(),
                MessageKind::Warning,
                3.0,
            );
            return;
        };
        let raw_name = if self.game_title.is_empty() {
            self.game_path.as_deref().unwrap_or("tsunderestation")
        } else {
            &self.game_title
        };
        let game_path = self.game_path.clone();
        match screenshot::capture(&frame, raw_name, &crate::config::screenshots_dir()) {
            Ok(path) => {
                if let Some(game_path) = game_path {
                    if let Err(error) = self
                        .collection
                        .attach_screenshot(Path::new(&game_path), &path)
                    {
                        log::warn!("Could not attach screenshot to collection: {error:#}");
                    }
                }
                self.push_toast(
                    format!("Screenshot saved to {}", path.display()),
                    MessageKind::Info,
                    4.0,
                )
            }
            Err(error) => self.push_toast(
                format!("Could not save screenshot: {error:#}"),
                MessageKind::Error,
                6.0,
            ),
        }
    }

    fn copy_screenshot(&mut self) {
        let Some((frame, _)) = self.host.video.latest() else {
            self.push_toast(
                "No video frame is available yet".into(),
                MessageKind::Warning,
                3.0,
            );
            return;
        };
        match self.clipboard.copy_frame(frame) {
            Ok(()) => self.push_toast(
                "Copying screenshot to clipboard…".into(),
                MessageKind::Info,
                2.0,
            ),
            Err(error) => self.push_toast(
                format!("Could not copy screenshot: {error:#}"),
                MessageKind::Error,
                6.0,
            ),
        }
    }

    fn poll_clipboard(&mut self) {
        while let Some(result) = self.clipboard.poll() {
            match result {
                Ok(()) => self.push_toast(
                    "Screenshot copied to clipboard".into(),
                    MessageKind::Info,
                    3.0,
                ),
                Err(error) => self.push_toast(
                    format!("Could not copy screenshot: {error:#}"),
                    MessageKind::Error,
                    6.0,
                ),
            }
        }
    }

    fn toggle_fps_display(&mut self, notify: bool) {
        self.config.show_fps = !self.config.show_fps;
        let _ = self.config.save();
        if notify {
            self.push_toast(
                if self.config.show_fps {
                    "FPS/status overlay on"
                } else {
                    "FPS/status overlay off"
                }
                .into(),
                MessageKind::Info,
                2.0,
            );
        }
    }

    fn handle_hotkeys(&mut self, ctx: &egui::Context) {
        if self.screen != Screen::Game {
            return;
        }
        // Game hotkeys are disabled while one of the frontend's text-entry
        // windows is open. Selectable labels can take focus too, so don't use
        // egui_wants_keyboard_input() here.
        let typing = self.file_browser.is_some();
        if !typing {
            if ctx.input(|i| i.key_pressed(egui::Key::Escape) || i.key_pressed(egui::Key::F1)) {
                if self.swap_disc_open {
                    self.swap_disc_open = false;
                } else {
                    self.toggle_overlay();
                }
            }
            if ctx.input(|i| i.key_pressed(egui::Key::F5)) {
                self.worker.send(Command::SaveState(self.quick_slot));
            }
            if ctx.input(|i| i.key_pressed(egui::Key::F8)) {
                self.worker.send(Command::LoadState(self.quick_slot));
            }
            if ctx.input(|i| i.key_pressed(egui::Key::F3)) {
                self.toggle_fps_display(true);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::F11)) {
                self.toggle_fullscreen(ctx);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::F12)) {
                self.take_screenshot();
            }
            if self.overlay_open {
                if ctx.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
                    self.handle_overlay_nav(NavAction::Up, ctx);
                }
                if ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                    self.handle_overlay_nav(NavAction::Down, ctx);
                }
                if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft)) {
                    self.handle_overlay_nav(NavAction::Left, ctx);
                }
                if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
                    self.handle_overlay_nav(NavAction::Right, ctx);
                }
                if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                    self.handle_overlay_nav(NavAction::Confirm, ctx);
                }
            }
        }
        let fast = fast_forward_enabled(
            self.fast_forward_latched,
            ctx.input(|i| i.key_down(egui::Key::Tab)),
            self.overlay_open,
            typing,
        );
        self.host
            .fast_forward
            .store(fast, std::sync::atomic::Ordering::Relaxed);
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
        self.config.fullscreen = self.fullscreen;
        let _ = self.config.save();
    }

    fn toggle_overlay(&mut self) {
        if self.overlay_open {
            self.close_overlay();
        } else {
            self.open_overlay();
        }
    }

    fn open_overlay(&mut self) {
        if self.overlay_open {
            return;
        }
        self.overlay_open = true;
        self.menu_selection = 0;
        self.swap_disc_open = false;
        self.paused_by_overlay = false;
        if self.config.input.pause_on_menu && !self.paused {
            self.paused = true;
            self.paused_by_overlay = true;
            self.worker.send(Command::Pause(true));
        }
    }

    fn close_overlay(&mut self) {
        if !self.overlay_open {
            return;
        }
        self.overlay_open = false;
        self.swap_disc_open = false;

        if self.screen == Screen::Game {
            // Drop the button press that selected Resume/Close immediately so
            // the core cannot observe it on the first resumed frame, then keep
            // suppressing until the pad returns to neutral.
            self.host.input.clear();
            self.sdl
                .suppress_input_until_release(Duration::from_millis(1000));
        }

        if self.paused_by_overlay {
            self.paused = false;
            self.paused_by_overlay = false;
            self.worker.send(Command::Pause(false));
        }
    }

    fn load_port_devices(&self) -> [Option<u32>; PORTS] {
        let p2 = if self.sdl.player_instance(1).is_some() {
            self.port_devices[1]
        } else {
            None
        };
        [self.port_devices[0], p2]
    }

    fn start_bios(&mut self) {
        if self.core_info.is_none() {
            return;
        }
        self.host.input.clear();
        self.sdl
            .suppress_input_until_release(Duration::from_millis(1000));
        self.keyboard_lockout = true;
        self.loading_game = true;
        self.last_error = None;
        let port_devices = self.load_port_devices();
        self.p2_port_active = port_devices[1].is_some();
        self.worker.send(Command::BootBios { port_devices });
    }

    fn start_game(&mut self) {
        let path = self.config.last_game.trim().to_string();
        if path.is_empty() {
            self.push_toast("Choose a game first".into(), MessageKind::Warning, 3.0);
            return;
        }
        if !Path::new(&path).exists() {
            self.push_toast(format!("Game not found: {path}"), MessageKind::Error, 5.0);
            return;
        }
        if self.core_info.is_none() {
            self.push_toast("Core is still starting".into(), MessageKind::Warning, 3.0);
            return;
        }
        self.host.input.clear();
        self.sdl
            .suppress_input_until_release(Duration::from_millis(1000));
        self.keyboard_lockout = true;
        self.loading_game = true;
        self.last_error = None;
        let port_devices = self.load_port_devices();
        self.p2_port_active = port_devices[1].is_some();
        self.worker.send(Command::LoadGame { path, port_devices });
    }

    fn quit_to_launcher(&mut self) {
        self.worker.send(Command::Pause(false));
        self.worker.send(Command::UnloadGame);
        self.host
            .fast_forward
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.clear_collection_textures();
        self.screen = Screen::Launcher;
        self.screen_stack.clear();
        self.fast_forward_latched = false;
        self.launcher_focus = 0;
        self.overlay_open = false;
        self.paused = false;
        self.paused_by_overlay = false;
        self.loading_game = false;
        self.fps.reset();
        self.host.input.clear();
        self.sdl
            .suppress_input_until_release(Duration::from_millis(1000));
        self.keyboard_lockout = true;
        self.p2_port_active = false;
        self.texture = None;
    }

    fn update_texture(&mut self, ctx: &egui::Context) {
        let Some((frame, seq)) = self.host.video.latest() else {
            return;
        };
        if seq == self.texture_seq && self.texture.is_some() {
            return;
        }
        let image =
            egui::ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.rgba);
        if let Some(texture) = self.texture.as_mut() {
            if self.texture_size == [frame.width, frame.height] {
                texture.set(image, egui::TextureOptions::NEAREST);
                self.texture_seq = seq;
                return;
            }
        }
        self.texture = Some(ctx.load_texture(
            format!("game-frame-{seq}"),
            image,
            egui::TextureOptions::NEAREST,
        ));
        self.texture_seq = seq;
        self.texture_size = [frame.width, frame.height];
    }

    fn launcher_items(&self) -> Vec<LauncherItem> {
        LauncherItem::launcher_items()
    }

    fn launcher_label(&self, item: LauncherItem) -> String {
        match item {
            LauncherItem::Play => "Play".to_string(),
            LauncherItem::BootBios => "Boot BIOS".to_string(),
            LauncherItem::BrowseGame => "Browse game…".to_string(),
            LauncherItem::AddBios => "Add BIOS image…".to_string(),
            LauncherItem::OpenBios => "Open BIOS folder".to_string(),
            LauncherItem::Controller => format!(
                "Player 1 controller: {}  (Left/Right)",
                self.sdl.player_name(0).unwrap_or("None detected")
            ),
            LauncherItem::ControllerP2 => {
                let name = self.sdl.player_name(1).unwrap_or_else(|| {
                    if self.sdl.player_guid(1).is_empty() {
                        "None"
                    } else {
                        "Disconnected"
                    }
                });
                format!("Player 2 controller: {name}  (Left/Right)")
            }
            LauncherItem::RescanControllers => "Rescan controllers".to_string(),
            LauncherItem::ControllerSettings => "Controller settings…".to_string(),
            LauncherItem::MemoryCardManager => "Memory Card Manager…".to_string(),
            LauncherItem::GameCollection => "Game Collection…".to_string(),
            LauncherItem::ToggleSplash => format!(
                "Show splash on startup: {}",
                if self.config.show_splash { "On" } else { "Off" }
            ),
            LauncherItem::ToggleFps => format!(
                "FPS/status overlay: {}",
                if self.config.show_fps { "On" } else { "Off" }
            ),
            LauncherItem::ToggleR3FastForward => format!(
                "R3 fast-forward: {}",
                if self.config.r3_fast_forward {
                    "On"
                } else {
                    "Off"
                }
            ),
            LauncherItem::ToggleStartupScreen => format!(
                "Startup screen: {}",
                if self.config.startup_screen == "collection" {
                    "Game Collection"
                } else {
                    "Launcher"
                }
            ),
            LauncherItem::ToggleFullscreen => "Toggle fullscreen".to_string(),
            LauncherItem::Settings => "Settings…".to_string(),
            LauncherItem::Quit => "Quit TsundereStation".to_string(),
        }
    }

    fn open_page(&mut self, screen: Screen) {
        if self.screen == screen {
            return;
        }
        self.screen_stack.push(self.screen);
        self.screen = screen;
    }

    fn back_page(&mut self) {
        let current = self.screen;
        let previous = self.screen_stack.pop().unwrap_or(Screen::Launcher);
        self.screen = previous;
        if matches!(
            current,
            Screen::Collection | Screen::CollectionEdit | Screen::CollectionViewer
        ) && !matches!(
            previous,
            Screen::Collection | Screen::CollectionEdit | Screen::CollectionViewer
        ) {
            self.clear_collection_textures();
        }
    }

    fn open_settings(&mut self) {
        self.settings_pane = SettingsPane::Sidebar;
        self.settings_sidebar_focus = self
            .settings_categories()
            .iter()
            .position(|(key, _)| key == &self.settings_category)
            .unwrap_or(0);
        self.settings_content_focus = 0;
        self.open_page(Screen::Settings);
    }

    fn open_controller(&mut self) {
        self.open_page(Screen::Controller);
    }

    fn open_memory_card(&mut self) {
        self.memory_card.open();
        self.open_page(Screen::MemoryCard);
    }

    fn open_collection(&mut self) {
        self.collection_selected = 0;
        self.collection_screenshot_selected = 0;
        self.collection_viewer = None;
        self.collection_focus = if self.collection.entries().is_empty() {
            CollectionFocus::AddGame
        } else {
            CollectionFocus::Showcase
        };
        self.open_page(Screen::Collection);
        self.request_collection_screenshot_scan();
    }

    fn request_collection_screenshot_scan(&mut self) {
        if self.collection_screenshot_scan_requested {
            return;
        }
        let requested = self
            .collection_worker
            .send(CollectionJob::DiscoverScreenshots {
                entries: self.collection.screenshot_games(),
                directory: crate::config::screenshots_dir(),
            });
        self.collection_screenshot_scan_requested = requested;
    }

    fn cycle_controller(&mut self, player: usize) {
        self.cycle_controller_dir(player, 1);
    }

    fn cycle_controller_dir(&mut self, player: usize, delta: i32) {
        if player >= PORTS {
            return;
        }
        let other = 1 - player;
        let other_instance = self.sdl.player_instance(other);
        let candidates: Vec<ControllerEntry> = self
            .sdl
            .controllers()
            .iter()
            .filter(|entry| Some(entry.instance_id) != other_instance)
            .cloned()
            .collect();
        if candidates.is_empty() {
            let message = if player == 0 {
                "No controller detected"
            } else {
                "No second controller detected"
            };
            self.push_toast(message.into(), MessageKind::Warning, 3.0);
            return;
        }

        let mut choices: Vec<Option<ControllerEntry>> = Vec::new();
        if player == 1 {
            choices.push(None);
        }
        choices.extend(candidates.into_iter().map(Some));

        let current_instance = self.sdl.player_instance(player);
        let current = choices
            .iter()
            .position(|choice| choice.as_ref().map(|entry| entry.instance_id) == current_instance)
            .unwrap_or(0) as i32;
        let next = (current + delta).rem_euclid(choices.len() as i32) as usize;

        match &choices[next] {
            Some(entry) => {
                let instance = entry.instance_id;
                let guid = entry.guid.clone();
                self.sdl.set_player_instance(player, Some(instance));
                if player == 0 {
                    self.config.controller_guid = guid;
                } else {
                    self.config.controller_guid_p2 = guid;
                }
            }
            None => {
                self.sdl.set_player_instance(player, None);
                self.config.controller_guid_p2.clear();
            }
        }
        self.ensure_player2_device();
        let _ = self.config.save();
        self.sync_player2_port();
    }

    fn open_browser(&mut self, kind: BrowseKind) {
        self.browse_purpose = None;
        let start = match kind {
            BrowseKind::Game | BrowseKind::CollectionGame => {
                let path = Path::new(&self.config.last_game);
                if path.is_file() {
                    path.parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(crate::config::home_dir)
                } else {
                    crate::config::home_dir()
                }
            }
            BrowseKind::Bios => crate::config::home_dir(),
            BrowseKind::MemoryCard | BrowseKind::Image => crate::config::home_dir(),
        };
        let extensions = match kind {
            BrowseKind::Game | BrowseKind::CollectionGame => self
                .core_info
                .as_ref()
                .map(|info| {
                    info.extensions
                        .split('|')
                        .map(|s| s.to_string())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_else(|| {
                    vec![
                        "cue".into(),
                        "bin".into(),
                        "chd".into(),
                        "iso".into(),
                        "pbp".into(),
                        "m3u".into(),
                    ]
                }),
            BrowseKind::Bios => vec!["bin".into(), "rom".into(), "img".into()],
            BrowseKind::MemoryCard => {
                vec!["srm".into(), "mcd".into(), "mcr".into(), "gme".into()]
            }
            BrowseKind::Image => vec!["jpg".into(), "jpeg".into(), "png".into(), "webp".into()],
        };
        self.file_browser = Some(FileBrowser::new(kind, &start, extensions));
    }

    fn open_collection_game_browser(&mut self) {
        self.open_browser(BrowseKind::CollectionGame);
        self.browse_purpose = Some(BrowsePurpose::AddCollectionGame);
    }

    fn open_collection_image_browser(&mut self, purpose: BrowsePurpose) {
        self.open_browser(BrowseKind::Image);
        self.browse_purpose = Some(purpose);
    }

    fn activate_launcher_item(&mut self, item: LauncherItem, ctx: &egui::Context) {
        match item {
            LauncherItem::Play => self.start_game(),
            LauncherItem::BootBios => self.start_bios(),
            LauncherItem::BrowseGame => self.open_browser(BrowseKind::Game),
            LauncherItem::AddBios => self.open_browser(BrowseKind::Bios),
            LauncherItem::OpenBios => {
                let _ = std::process::Command::new("xdg-open")
                    .arg(&self.config.bios_dir)
                    .spawn();
            }
            LauncherItem::Controller | LauncherItem::ControllerP2 => {
                self.open_controller();
            }
            LauncherItem::RescanControllers => {
                self.sdl.refresh_controllers();
                self.ensure_player2_device();
                self.push_toast("Controllers rescanned".into(), MessageKind::Info, 2.0);
            }
            LauncherItem::ControllerSettings => self.open_controller(),
            LauncherItem::MemoryCardManager => self.open_memory_card(),
            LauncherItem::GameCollection => self.open_collection(),
            LauncherItem::ToggleSplash => {
                self.config.show_splash = !self.config.show_splash;
                let _ = self.config.save();
            }
            LauncherItem::ToggleFps => self.toggle_fps_display(false),
            LauncherItem::ToggleR3FastForward => {
                self.config.r3_fast_forward = !self.config.r3_fast_forward;
                if !self.config.r3_fast_forward {
                    self.fast_forward_latched = false;
                    self.host
                        .fast_forward
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                }
                let _ = self.config.save();
            }
            LauncherItem::ToggleStartupScreen => {
                self.config.startup_screen = if self.config.startup_screen == "collection" {
                    "launcher".into()
                } else {
                    "collection".into()
                };
                let _ = self.config.save();
            }
            LauncherItem::ToggleFullscreen => self.toggle_fullscreen(ctx),
            LauncherItem::Settings => self.open_settings(),
            LauncherItem::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
    }

    fn handle_launcher_nav(&mut self, nav: NavAction, ctx: &egui::Context) {
        let items = self.launcher_items();
        if items.is_empty() {
            return;
        }
        if self.launcher_focus >= items.len() {
            self.launcher_focus = 0;
        }
        match nav {
            NavAction::Up => {
                self.launcher_focus = (self.launcher_focus + items.len() - 1) % items.len();
            }
            NavAction::Down => {
                self.launcher_focus = (self.launcher_focus + 1) % items.len();
            }
            NavAction::Left | NavAction::Right => match items[self.launcher_focus] {
                LauncherItem::Controller => self.cycle_controller(0),
                LauncherItem::ControllerP2 => self.cycle_controller(1),
                _ => {}
            },
            NavAction::Confirm => {
                let item = items[self.launcher_focus];
                self.activate_launcher_item(item, ctx);
            }
            NavAction::Cancel | NavAction::PrevTab | NavAction::NextTab | NavAction::Edit => {}
        }
    }

    fn launcher(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let items = self.launcher_items();
        if self.launcher_focus >= items.len() {
            self.launcher_focus = items.len().saturating_sub(1);
        }

        egui::CentralPanel::default().show(ui, |ui| {
            if self.file_browser.is_none() {
                egui::Panel::bottom("launcher-hint")
                    .show_separator_line(false)
                    .show(ui, |ui| {
                        controller_hint(
                            ui,
                            "D-pad / left stick: move  ·  Cross: select  ·  Left/Right: change player controller",
                            &self.ui_theme,
                        );
                    });
            }
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let max_width = 1100.0f32;
                    let available = ui.available_width();
                    let side = ((available - max_width) * 0.5).max(0.0);
                    ui.horizontal_top(|ui| {
                        ui.add_space(side);
                        ui.vertical(|ui| {
                            ui.set_max_width(max_width.min(available));
                            ui.add_space(8.0);

                            ui.horizontal(|ui| {
                                if let Some(texture_id) =
                                    self.logo_texture.as_ref().map(|t| t.id())
                                {
                                    let (rect, _) = ui.allocate_exact_size(
                                        egui::vec2(84.0, 84.0),
                                        egui::Sense::hover(),
                                    );
                                    ui.painter().image(
                                        texture_id,
                                        rect,
                                        egui::Rect::from_min_max(
                                            egui::pos2(0.0, 0.0),
                                            egui::pos2(1.0, 1.0),
                                        ),
                                        egui::Color32::WHITE,
                                    );
                                }
                                ui.vertical(|ui| {
                                    ui.heading("TsundereStation");
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "A SwanStation frontend in Rust · v{}",
                                            env!("CARGO_PKG_VERSION")
                                        ))
                                        .weak()
                                        .size(18.0),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if let Some(info) = &self.core_info {
                                            ui.weak(format!(
                                                "{} core {}",
                                                info.name, info.version
                                            ));
                                        } else {
                                            ui.spinner();
                                            ui.weak("Loading core…");
                                        }
                                    },
                                );
                            });

                            ui.add_space(10.0);
                            ui.label(
                                egui::RichText::new("Game path")
                                    .strong()
                                    .color(self.ui_theme.text),
                            );
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(
                                        &mut self.config.last_game,
                                    )
                                    .desired_width(700.0)
                                    .hint_text("/path/to/game.cue"),
                                );
                            });
                            ui.add_space(2.0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "BIOS: {} image(s) in {}",
                                    self.bios_files.len(),
                                    self.config.bios_dir.display()
                                ))
                                .small()
                                .weak(),
                            );
                            ui.separator();

                            for (index, item) in items.iter().enumerate() {
                                if matches!(
                                    item,
                                    LauncherItem::AddBios
                                        | LauncherItem::Controller
                                        | LauncherItem::ControllerP2
                                        | LauncherItem::MemoryCardManager
                                        | LauncherItem::ToggleSplash
                                        | LauncherItem::Settings
                                ) {
                                    ui.separator();
                                }
                                let focused = index == self.launcher_focus;
                                let label = self.launcher_label(*item);
                                let response = tv_row(ui, focused, &label, &self.ui_theme, ("launcher", index));
                                if response.clicked() {
                                    self.launcher_focus = index;
                                    self.activate_launcher_item(*item, &ctx);
                                }
                                if focused {
                                    response.scroll_to_me(Some(egui::Align::Center));
                                }
                            }

                            ui.add_space(12.0);
                        });
                    });
                });
        });
    }

    fn game(&mut self, ui: &mut egui::Ui) {
        self.update_texture(ui.ctx());
        egui::CentralPanel::no_frame().show(ui, |ui| {
            let (rect, _) = ui.allocate_exact_size(ui.available_size(), egui::Sense::hover());
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::ZERO, egui::Color32::BLACK);
            if let Some(texture) = &self.texture {
                let image_rect =
                    game_image_rect(rect, self.texture_size, self.config.stretch_to_fill);
                let shader_settings = ShaderSettings::from_config(&self.config);
                let shader_failed = self.shader.lock().unwrap().error().is_some();
                if shader_settings.preset != ShaderPreset::Off && !shader_failed {
                    let shader = self.shader.clone();
                    let texture_id = texture.id();
                    let game_size = self.texture_size;
                    let callback = eframe::egui_glow::CallbackFn::new(move |info, painter| {
                        if let Ok(mut state) = shader.lock() {
                            if let Err(e) =
                                state.paint(painter, info, texture_id, game_size, shader_settings)
                            {
                                log::warn!("shader: {e:#}");
                            }
                        }
                    });
                    ui.painter().add(egui::Shape::Callback(egui::PaintCallback {
                        rect: image_rect,
                        callback: Arc::new(callback),
                    }));
                } else {
                    ui.painter().image(
                        texture.id(),
                        image_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                }
            } else {
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Starting…",
                    egui::FontId::proportional(24.0),
                    self.ui_theme.muted,
                );
            }

            let fast_forward = self
                .host
                .fast_forward
                .load(std::sync::atomic::Ordering::Relaxed);
            let status = if self.config.show_fps {
                let mut info = self.fps.display();
                info.push_str(if self.host.hardware_active() {
                    " · HW"
                } else {
                    " · SW"
                });
                if self.paused {
                    info.push_str(" · paused");
                }
                if fast_forward {
                    info.push_str(" · >>");
                }
                Some(info)
            } else if fast_forward {
                Some(">>".to_string())
            } else {
                None
            };
            if let Some(info) = status {
                ui.painter().text(
                    rect.left_top() + egui::vec2(10.0, 10.0),
                    egui::Align2::LEFT_TOP,
                    info,
                    egui::FontId::monospace(17.0),
                    self.ui_theme.muted,
                );
            }
        });

        if self.overlay_open {
            self.overlay_window(ui.ctx());
        }
    }

    fn overlay_window(&mut self, ctx: &egui::Context) {
        let title = if self.game_title.is_empty() {
            "Menu".to_string()
        } else {
            self.game_title.clone()
        };
        let fps = self.fps.display();
        let state_identity = self
            .game_path
            .as_deref()
            .map(Path::new)
            .unwrap_or_else(|| Path::new("bios"));
        let state_exists =
            state_path(&self.config.state_dir, state_identity, self.quick_slot).exists();
        let actions = self.overlay_actions();
        if self.menu_selection >= actions.len() {
            self.menu_selection = 0;
        }
        let mut clicked = None;

        egui::Window::new(title)
            .id(egui::Id::new("game-menu"))
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_min_width(620.0);
                ui.heading(if self.paused { "Paused" } else { "Menu" });
                ui.weak(if self.config.show_fps {
                    format!("{fps} · slot {}", self.quick_slot)
                } else {
                    format!("slot {}", self.quick_slot)
                });
                if self.disc_labels.len() > 1 {
                    let current = self.disc_index.min(self.disc_labels.len() - 1);
                    ui.label(format!(
                        "Disc {}/{}: {}",
                        current + 1,
                        self.disc_labels.len(),
                        self.disc_labels[current]
                    ));
                }
                ui.horizontal(|ui| {
                    ui.label("Slot");
                    egui::ComboBox::from_id_salt("save-slot")
                        .selected_text(self.quick_slot.to_string())
                        .width(80.0)
                        .show_ui(ui, |ui| {
                            for slot in 0..=9 {
                                ui.selectable_value(&mut self.quick_slot, slot, slot.to_string());
                            }
                        });
                    ui.weak(if state_exists {
                        "state exists"
                    } else {
                        "empty"
                    });
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(570.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for (index, (action, label)) in actions.iter().enumerate() {
                            let focused = self.menu_selection == index;
                            let response =
                                tv_row(ui, focused, label, &self.ui_theme, ("overlay", index));
                            if response.clicked() {
                                self.menu_selection = index;
                                clicked = Some((index, *action));
                            }
                            if focused {
                                response.scroll_to_me(Some(egui::Align::Center));
                            }
                        }
                    });
                ui.separator();
                controller_hint(
                    ui,
                    "D-pad/stick: move  ·  Cross: select  ·  Circle/PS: close  ·  Left/Right: slot  ·  R3: fast-forward",
                    &self.ui_theme,
                );
            });

        if let Some((index, action)) = clicked {
            self.menu_selection = index;
            self.activate_overlay_action(action, ctx);
        }
        if self.swap_disc_open {
            self.swap_disc_window(ctx);
        }
    }

    fn settings_categories(&self) -> Vec<(String, String)> {
        let mut categories = vec![
            ("appearance".to_string(), "Appearance".to_string()),
            ("video".to_string(), "Video".to_string()),
            (String::new(), "All options".to_string()),
            ("uncategorized".to_string(), "Uncategorized".to_string()),
        ];
        if let Some(info) = &self.core_info {
            for category in &info.categories {
                categories.push((
                    category.key.clone(),
                    settings_category_label(&category.key, &category.label).to_string(),
                ));
            }
        }
        categories
    }

    fn settings_visible_option_keys(&self) -> Vec<String> {
        let Some(info) = &self.core_info else {
            return Vec::new();
        };
        let store = self.host.options.read().unwrap();
        let search = self.settings_search.to_lowercase();
        let category_keys: Vec<&str> = info
            .categories
            .iter()
            .map(|category| category.key.as_str())
            .collect();
        let mut keys = Vec::new();
        for option in &info.options {
            if option.key == "swanstation_GPU_ResolutionScale" {
                continue;
            }
            if !store.visible.get(&option.key).copied().unwrap_or(true) {
                continue;
            }
            let category_matches = self.settings_category.is_empty()
                || (self.settings_category == "uncategorized"
                    && (option.category_key.is_empty()
                        || !category_keys.contains(&option.category_key.as_str())))
                || option.category_key == self.settings_category;
            if !category_matches {
                continue;
            }
            if !search.is_empty()
                && !option.label.to_lowercase().contains(&search)
                && !option.info.to_lowercase().contains(&search)
                && !option.key.to_lowercase().contains(&search)
            {
                continue;
            }
            keys.push(option.key.clone());
        }
        keys
    }

    fn settings_entries(&self) -> Vec<SettingsEntry> {
        match self.settings_category.as_str() {
            "appearance" => {
                let search = self.settings_search.to_lowercase();
                let mut entries = vec![SettingsEntry::ReloadThemes];
                for theme in &self.themes {
                    if search.is_empty() || theme.name.to_lowercase().contains(&search) {
                        entries.push(SettingsEntry::Theme(theme.name.clone()));
                    }
                }
                entries
            }
            "video" => vec![
                SettingsEntry::ShaderPreset,
                SettingsEntry::ShaderSlider(ShaderSliderControl::Bloom),
                SettingsEntry::ShaderSlider(ShaderSliderControl::Scanlines),
                SettingsEntry::ShaderSlider(ShaderSliderControl::Curvature),
                SettingsEntry::ShaderSlider(ShaderSliderControl::Mask),
                SettingsEntry::ShaderSlider(ShaderSliderControl::Vignette),
                SettingsEntry::ShaderReset,
            ],
            _ => {
                let mut entries = vec![SettingsEntry::ResetAll, SettingsEntry::RestartCore];
                if self.settings_category == "display" {
                    entries.push(SettingsEntry::StretchToFill);
                }
                let overrides = self.host.options.read().unwrap().overrides.clone();
                for key in self.settings_visible_option_keys() {
                    entries.push(SettingsEntry::Option(key.clone()));
                    if overrides.contains_key(&key) {
                        entries.push(SettingsEntry::OptionReset(key));
                    }
                }
                entries
            }
        }
    }

    fn option_values(&self, key: &str) -> Vec<(String, String)> {
        self.core_info
            .as_ref()
            .and_then(|info| info.options.iter().find(|option| option.key == key))
            .map(|option| option.values.clone())
            .unwrap_or_default()
    }

    fn persist_core_options(&mut self, restart_on_launcher: bool) {
        self.config.core_options = self
            .host
            .options
            .read()
            .unwrap()
            .overrides
            .clone()
            .into_iter()
            .collect();
        let _ = self.config.save();
        if restart_on_launcher && self.screen == Screen::Launcher && !self.loading_game {
            self.worker.send(Command::RestartCore);
            self.push_toast("Applying settings…".into(), MessageKind::Info, 2.0);
        }
    }

    fn cycle_option_value(&mut self, key: &str, delta: i32) {
        let values = self.option_values(key);
        if values.is_empty() {
            return;
        }
        let current = self.host.option_value(key).unwrap_or_default();
        let index = values
            .iter()
            .position(|(value, _)| value == &current)
            .unwrap_or(0) as i32;
        let next = (index + delta).rem_euclid(values.len() as i32) as usize;
        self.host.set_option(key, values[next].0.clone());
        self.persist_core_options(true);
    }

    fn reset_option_value(&mut self, key: &str) {
        self.host.reset_option(key);
        self.persist_core_options(true);
    }

    fn reset_all_options(&mut self) {
        self.host.options.write().unwrap().reset_all();
        self.persist_core_options(true);
    }

    fn apply_shader_preset(&mut self, preset: ShaderPreset) {
        self.config.shader_preset = preset.as_str().to_string();
        let defaults = preset.defaults();
        self.config.shader_bloom = defaults.bloom;
        self.config.shader_scanlines = defaults.scanlines;
        self.config.shader_curvature = defaults.curvature;
        self.config.shader_mask = defaults.mask;
        self.config.shader_vignette = defaults.vignette;
        self.shader.lock().unwrap().clear_error();
        let _ = self.config.save();
    }

    fn adjust_shader_slider(&mut self, control: ShaderSliderControl, delta: i32) {
        let (value, step, min, max) = match control {
            ShaderSliderControl::Bloom => (&mut self.config.shader_bloom, 0.05, 0.0, 2.0),
            ShaderSliderControl::Scanlines => (&mut self.config.shader_scanlines, 0.05, 0.0, 1.0),
            ShaderSliderControl::Curvature => (&mut self.config.shader_curvature, 0.005, 0.0, 0.25),
            ShaderSliderControl::Mask => (&mut self.config.shader_mask, 0.05, 0.0, 1.0),
            ShaderSliderControl::Vignette => (&mut self.config.shader_vignette, 0.05, 0.0, 1.0),
        };
        *value = (*value + delta as f32 * step).clamp(min, max);
        let _ = self.config.save();
    }

    fn reset_shader_defaults(&mut self) {
        let preset = ShaderPreset::parse(&self.config.shader_preset);
        self.apply_shader_preset(preset);
    }

    fn cycle_shader_preset(&mut self, delta: i32) {
        let current = ShaderPreset::parse(&self.config.shader_preset);
        let index = ShaderPreset::ALL
            .iter()
            .position(|preset| *preset == current)
            .unwrap_or(0) as i32;
        let next = (index + delta).rem_euclid(ShaderPreset::ALL.len() as i32) as usize;
        self.apply_shader_preset(ShaderPreset::ALL[next]);
    }

    fn handle_settings_nav(&mut self, nav: NavAction, ctx: &egui::Context) {
        let categories = self.settings_categories();
        match self.settings_pane {
            SettingsPane::Sidebar => match nav {
                NavAction::Up => {
                    if !categories.is_empty() {
                        self.settings_sidebar_focus =
                            (self.settings_sidebar_focus + categories.len() - 1) % categories.len();
                        self.settings_category = categories[self.settings_sidebar_focus].0.clone();
                    }
                }
                NavAction::Down => {
                    if !categories.is_empty() {
                        self.settings_sidebar_focus =
                            (self.settings_sidebar_focus + 1) % categories.len();
                        self.settings_category = categories[self.settings_sidebar_focus].0.clone();
                    }
                }
                NavAction::Right | NavAction::Confirm => {
                    if let Some((key, _)) = categories.get(self.settings_sidebar_focus) {
                        self.settings_category = key.clone();
                        self.settings_pane = SettingsPane::Content;
                        self.settings_content_focus = 0;
                    }
                }
                NavAction::Left | NavAction::PrevTab | NavAction::NextTab | NavAction::Edit => {}
                NavAction::Cancel => self.back_page(),
            },
            SettingsPane::Content => {
                let entries = self.settings_entries();
                if entries.is_empty() {
                    self.settings_pane = SettingsPane::Sidebar;
                    return;
                }
                self.settings_content_focus = self.settings_content_focus.min(entries.len() - 1);
                match nav {
                    NavAction::Up => {
                        self.settings_content_focus =
                            (self.settings_content_focus + entries.len() - 1) % entries.len();
                    }
                    NavAction::Down => {
                        self.settings_content_focus =
                            (self.settings_content_focus + 1) % entries.len();
                    }
                    NavAction::Left => self.adjust_settings_entry(-1),
                    NavAction::Right => self.adjust_settings_entry(1),
                    NavAction::Confirm => self.activate_settings_entry(ctx),
                    NavAction::PrevTab | NavAction::NextTab | NavAction::Edit => {}
                    NavAction::Cancel => self.settings_pane = SettingsPane::Sidebar,
                }
            }
        }
    }

    fn adjust_settings_entry(&mut self, delta: i32) {
        let entries = self.settings_entries();
        let Some(entry) = entries.get(self.settings_content_focus) else {
            return;
        };
        match entry {
            SettingsEntry::Option(key) => self.cycle_option_value(key, delta),
            SettingsEntry::ShaderPreset => self.cycle_shader_preset(delta),
            SettingsEntry::ShaderSlider(control) => self.adjust_shader_slider(*control, delta),
            _ => {}
        }
    }

    fn activate_settings_entry(&mut self, ctx: &egui::Context) {
        let entries = self.settings_entries();
        let Some(entry) = entries.get(self.settings_content_focus).cloned() else {
            return;
        };
        match entry {
            SettingsEntry::ResetAll => self.reset_all_options(),
            SettingsEntry::RestartCore => {
                self.worker.send(Command::RestartCore);
                self.push_toast("Restarting core…".into(), MessageKind::Info, 2.0);
            }
            SettingsEntry::ReloadThemes => self.reload_theme_catalog(ctx),
            SettingsEntry::Theme(name) => self.apply_theme_name(&name, ctx),
            SettingsEntry::Option(key) => self.cycle_option_value(&key, 1),
            SettingsEntry::OptionReset(key) => self.reset_option_value(&key),
            SettingsEntry::ShaderPreset => self.cycle_shader_preset(1),
            SettingsEntry::ShaderSlider(_) => {}
            SettingsEntry::ShaderReset => self.reset_shader_defaults(),
            SettingsEntry::StretchToFill => {
                self.config.stretch_to_fill = !self.config.stretch_to_fill;
                let _ = self.config.save();
            }
        }
    }

    fn settings_page(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let Some(info) = self.core_info.as_ref() else {
            return;
        };
        let host = self.host.clone();
        let shader = self.shader.clone();
        let mut shader_dirty = false;
        let mut changes: Vec<(String, String)> = Vec::new();
        let mut resets: Vec<String> = Vec::new();
        let mut reset_all = false;
        let mut restart_core = false;

        let visible = host.options.read().unwrap().visible.clone();
        let overrides = host.options.read().unwrap().overrides.clone();
        let categories = self.settings_categories();
        let category_info: std::collections::HashMap<String, String> = info
            .categories
            .iter()
            .map(|category| (category.key.clone(), category.info.clone()))
            .collect();
        let settings_pane = self.settings_pane;
        let sidebar_focus = self.settings_sidebar_focus;
        let content_focus = self.settings_content_focus;
        let options = info.options.clone();
        let themes = self.themes.clone();
        let current_theme = self.config.theme.clone();
        let active_accent = self.ui_theme.accent;
        let theme_error = self.theme_error.clone();
        let mut theme_change: Option<String> = None;
        let mut reload_themes = false;
        let mut back = false;

        egui::CentralPanel::default().show(ui, |ui| {
            if theme::page_header(ui, "Settings", &self.ui_theme) {
                back = true;
            }
            theme::window_body(ui, |ui| {
                ui.horizontal(|ui| {
                    if self.settings_category == "video" {
                        ui.label("Game shader");
                        ui.weak("Applied live to the game view only.");
                    } else {
                        ui.label("Search");
                        let hint = if self.settings_category == "appearance" {
                            "filter themes"
                        } else {
                            "filter options"
                        };
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings_search)
                                .desired_width(320.0)
                                .hint_text(hint),
                        );
                        if self.settings_category == "appearance" {
                            let focused = settings_pane == SettingsPane::Content
                                && content_focus == 0;
                            let response = ui.button("Reload themes");
                            focus_ring(ui, response.rect, focused, &self.ui_theme);
                            if response.clicked() {
                                reload_themes = true;
                                self.settings_content_focus = 0;
                            }
                        } else if self.settings_category != "video" {
                            let reset_focused = settings_pane == SettingsPane::Content
                                && content_focus == 0;
                            let response = ui.button("Reset all");
                            focus_ring(ui, response.rect, reset_focused, &self.ui_theme);
                            if response.clicked() {
                                reset_all = true;
                                self.settings_content_focus = 0;
                            }
                            let restart_focused = settings_pane == SettingsPane::Content
                                && content_focus == 1;
                            let response = ui.button("Restart core");
                            focus_ring(ui, response.rect, restart_focused, &self.ui_theme);
                            if response.clicked() {
                                restart_core = true;
                                self.settings_content_focus = 1;
                            }
                            let selected = self
                                .host
                                .option_value("swanstation_GPU_Renderer")
                                .unwrap_or_else(|| "Auto".to_string());
                            let active = match self.host.renderer_decision() {
                                Some(RendererDecision::OpenGl) if self.host.hardware_active() => {
                                    "OpenGL (hardware)"
                                }
                                Some(RendererDecision::OpenGl) => {
                                    "OpenGL ready (waiting for frame)"
                                }
                                Some(RendererDecision::Software) if selected == "Software" => {
                                    "Software"
                                }
                                Some(RendererDecision::Software) => {
                                    "Software (OpenGL unavailable)"
                                }
                                None if selected == "Software" => "Software",
                                None => "renderer not negotiated yet",
                            };
                            ui.weak(format!("Renderer: {active} · selected {selected}"));
                        }
                    }
                });
                if self.settings_category == "appearance" {
                    ui.weak(format!(
                        "External themes are appended from {}",
                        theme::external_path().display()
                    ));
                    if let Some(error) = &theme_error {
                        ui.colored_label(self.ui_theme.error, error);
                    }
                } else if self.settings_category == "video" {
                    ui.weak(
                        "CRT/bloom post-processing sits on top of the game image. \
                         Presets are inspired approximations, not full CRT Royale or Blurpi shader packs.",
                    );
                } else {
                    ui.weak(
                        "Most options apply on the next frame. Use Restart core to re-read all options; \
                         options marked \"requires restart\" need it.",
                    );
                }
                ui.separator();

                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(230.0);
                        for (index, (key, label)) in categories.iter().enumerate() {
                            let focused =
                                settings_pane == SettingsPane::Sidebar
                                    && sidebar_focus == index;
                            let mut response =
                                ui.selectable_label(self.settings_category == *key, label);
                            if let Some(info) = category_info.get(key) {
                                if !info.is_empty() {
                                    response = response.on_hover_text(info);
                                }
                            }
                            focus_ring(ui, response.rect, focused, &self.ui_theme);
                            if response.clicked() {
                                self.settings_category = key.clone();
                                self.settings_sidebar_focus = index;
                                self.settings_content_focus = 0;
                                self.settings_pane = SettingsPane::Content;
                            }
                        }
                    });
                    ui.separator();
                    ui.vertical(|ui| {
                        ui.set_min_width(850.0);
                        if self.settings_category == "appearance" {
                            ui.heading("Theme");
                            ui.weak(
                                "Select a theme for the launcher, menus, settings and splash.",
                            );
                            ui.label(
                                egui::RichText::new(format!("Current theme: {current_theme}"))
                                    .color(self.ui_theme.muted),
                            );
                            ui.add_space(6.0);
                            let search = self.settings_search.to_lowercase();
                            let mut shown = 0;
                            let mut entry_index = 1;
                            egui::ScrollArea::vertical()
                                .auto_shrink([false, false])
                                .max_height((ui.available_height() - 16.0).max(200.0))
                                .show(ui, |ui| {
                                    for theme in &themes {
                                        if !search.is_empty()
                                            && !theme.name.to_lowercase().contains(&search)
                                        {
                                            continue;
                                        }
                                        shown += 1;
                                        let focused = settings_pane == SettingsPane::Content
                                            && content_focus == entry_index;
                                        let response = theme::theme_picker_row(
                                            ui,
                                            theme,
                                            theme.name == current_theme,
                                            active_accent,
                                        );
                                        focus_ring(ui, response.rect, focused, &self.ui_theme);
                                        if response.clicked() {
                                            theme_change = Some(theme.name.clone());
                                            self.settings_content_focus = entry_index;
                                        }
                                        if focused {
                                            response.scroll_to_me(Some(egui::Align::Center));
                                        }
                                        entry_index += 1;
                                        ui.add_space(6.0);
                                    }
                                    if shown == 0 {
                                        ui.weak("No matching themes.");
                                    }
                                });
                        } else if self.settings_category == "video" {
                            ui.heading("Game shader");
                            ui.weak(
                                "Applied to the game image only. Menus, FPS text and overlays stay sharp.",
                            );
                            ui.add_space(8.0);

                            let current_preset =
                                ShaderPreset::parse(&self.config.shader_preset);
                            let focused = settings_pane == SettingsPane::Content
                                && content_focus == 0;
                            let combo = egui::ComboBox::from_id_salt("shader-preset")
                                .width(300.0)
                                .selected_text(current_preset.label())
                                .show_ui(ui, |ui| {
                                    for preset in ShaderPreset::ALL {
                                        if ui
                                            .selectable_label(
                                                current_preset == preset,
                                                preset.label(),
                                            )
                                            .clicked()
                                        {
                                            self.apply_shader_preset(preset);
                                            shader_dirty = true;
                                        }
                                    }
                                });
                            focus_ring(ui, combo.response.rect, focused, &self.ui_theme);
                            if focused {
                                combo.response.scroll_to_me(Some(egui::Align::Center));
                            }
                            ui.add_space(8.0);

                            let mut changed = false;
                            let response = shader_slider(
                                ui,
                                &self.ui_theme,
                                &mut self.config.shader_bloom,
                                0.0..=2.0,
                                "Bloom strength",
                            );
                            focus_ring(
                                ui,
                                response.rect,
                                settings_pane == SettingsPane::Content && content_focus == 1,
                                &self.ui_theme,
                            );
                            changed |= response.changed();
                            let response = shader_slider(
                                ui,
                                &self.ui_theme,
                                &mut self.config.shader_scanlines,
                                0.0..=1.0,
                                "Scanline strength",
                            );
                            focus_ring(
                                ui,
                                response.rect,
                                settings_pane == SettingsPane::Content && content_focus == 2,
                                &self.ui_theme,
                            );
                            changed |= response.changed();
                            let response = shader_slider(
                                ui,
                                &self.ui_theme,
                                &mut self.config.shader_curvature,
                                0.0..=0.25,
                                "Curvature",
                            );
                            focus_ring(
                                ui,
                                response.rect,
                                settings_pane == SettingsPane::Content && content_focus == 3,
                                &self.ui_theme,
                            );
                            changed |= response.changed();
                            let response = shader_slider(
                                ui,
                                &self.ui_theme,
                                &mut self.config.shader_mask,
                                0.0..=1.0,
                                "Aperture mask",
                            );
                            focus_ring(
                                ui,
                                response.rect,
                                settings_pane == SettingsPane::Content && content_focus == 4,
                                &self.ui_theme,
                            );
                            changed |= response.changed();
                            let response = shader_slider(
                                ui,
                                &self.ui_theme,
                                &mut self.config.shader_vignette,
                                0.0..=1.0,
                                "Vignette",
                            );
                            focus_ring(
                                ui,
                                response.rect,
                                settings_pane == SettingsPane::Content && content_focus == 5,
                                &self.ui_theme,
                            );
                            changed |= response.changed();
                            if changed {
                                shader.lock().unwrap().clear_error();
                                shader_dirty = true;
                            }

                            ui.add_space(8.0);
                            let focused = settings_pane == SettingsPane::Content
                                && content_focus == 6;
                            let response = ui.button("Reset to preset defaults");
                            focus_ring(ui, response.rect, focused, &self.ui_theme);
                            if focused {
                                response.scroll_to_me(Some(egui::Align::Center));
                            }
                            if response.clicked() {
                                self.reset_shader_defaults();
                                shader_dirty = true;
                            }

                            if let Some(error) = shader.lock().unwrap().error() {
                                ui.add_space(6.0);
                                ui.colored_label(
                                    self.ui_theme.error,
                                    format!("Shader unavailable: {error}"),
                                );
                                ui.weak("Falling back to the unshaded game image.");
                            }

                            ui.add_space(10.0);
                            ui.weak(
                                "Soft CRT, Blurpi-inspired and Royale-inspired are built-in \
                                 approximations. They are not ports of the full external shader packs.",
                            );
                        } else {
                            egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .max_height((ui.available_height() - 16.0).max(200.0))
                            .show(ui, |ui| {
                                let search = self.settings_search.to_lowercase();
                                let mut shown = 0;
                                let mut entry_index = 2;
                                if self.settings_category == "display" {
                                    let focused = settings_pane == SettingsPane::Content
                                        && content_focus == 2;
                                    let response = ui.checkbox(
                                        &mut self.config.stretch_to_fill,
                                        "Stretch game to fill screen",
                                    );
                                    focus_ring(ui, response.rect, focused, &self.ui_theme);
                                    if focused {
                                        response.scroll_to_me(Some(egui::Align::Center));
                                    }
                                    if response.changed() {
                                        let _ = self.config.save();
                                    }
                                    if response.clicked() {
                                        self.settings_content_focus = 2;
                                    }
                                    ui.weak(
                                        "Fills the game view with no borders; geometry may be stretched.",
                                    );
                                    ui.separator();
                                    entry_index = 3;
                                }
                                egui::Grid::new("settings-options-grid")
                                    .num_columns(2)
                                    .striped(true)
                                    .spacing([16.0, 8.0])
                                    .show(ui, |ui| {
                                        for option in &options {
                                            if option.key == "swanstation_GPU_ResolutionScale" {
                                                continue;
                                            }
                                            if !visible.get(&option.key).copied().unwrap_or(true) {
                                                continue;
                                            }
                                            let category_matches = self
                                                .settings_category
                                                .is_empty()
                                                || (self.settings_category == "uncategorized"
                                                    && (option.category_key.is_empty()
                                                        || !categories.iter().any(|(key, _)| {
                                                            key == &option.category_key
                                                        })))
                                                || option.category_key == self.settings_category;
                                            if !category_matches {
                                                continue;
                                            }
                                            if !search.is_empty()
                                                && !option.label.to_lowercase().contains(&search)
                                                && !option.info.to_lowercase().contains(&search)
                                                && !option.key.to_lowercase().contains(&search)
                                            {
                                                continue;
                                            }
                                            shown += 1;
                                            let focused = settings_pane
                                                == SettingsPane::Content
                                                && content_focus == entry_index;
                                            let current = host
                                                .option_value(&option.key)
                                                .unwrap_or_else(|| option.default.clone());
                                            let current_label = option
                                                .values
                                                .iter()
                                                .find(|(v, _)| v == &current)
                                                .map(|(_, l)| l.as_str())
                                                .unwrap_or(current.as_str());
                                            let restart = option.label.contains("Restart")
                                                || option.info.contains("Restart")
                                                || option.info.contains("restart")
                                                || option.key == "swanstation_GPU_Renderer";
                                            ui.vertical(|ui| {
                                                ui.set_min_width(380.0);
                                                ui.label(
                                                    egui::RichText::new(&option.label)
                                                        .strong()
                                                        .color(self.ui_theme.text),
                                                );
                                                if restart {
                                                    ui.small(
                                                        egui::RichText::new("requires restart")
                                                            .color(self.ui_theme.warning),
                                                    );
                                                }
                                            });
                                            ui.horizontal(|ui| {
                                                let response = egui::ComboBox::from_id_salt(
                                                    format!("opt-{}", option.key),
                                                )
                                                .width(300.0)
                                                .selected_text(current_label)
                                                .show_ui(ui, |ui| {
                                                    for (value, label) in &option.values {
                                                        if ui
                                                            .selectable_label(
                                                                value == &current,
                                                                if label.is_empty() {
                                                                    value
                                                                } else {
                                                                    label
                                                                },
                                                            )
                                                            .clicked()
                                                        {
                                                            changes.push((
                                                                option.key.clone(),
                                                                value.clone(),
                                                            ));
                                                        }
                                                    }
                                                });
                                                focus_ring(
                                                    ui,
                                                    response.response.rect,
                                                    focused,
                                                    &self.ui_theme,
                                                );
                                                if response.response.clicked() {
                                                    self.settings_content_focus = entry_index;
                                                }
                                                if focused {
                                                    response
                                                        .response
                                                        .scroll_to_me(Some(egui::Align::Center));
                                                }
                                                entry_index += 1;
                                                if overrides.contains_key(&option.key) {
                                                    let reset_focused = settings_pane
                                                        == SettingsPane::Content
                                                        && content_focus == entry_index;
                                                    let reset_response =
                                                        ui.small_button("reset");
                                                    focus_ring(
                                                        ui,
                                                        reset_response.rect,
                                                        reset_focused,
                                                        &self.ui_theme,
                                                    );
                                                    if reset_response.clicked() {
                                                        resets.push(option.key.clone());
                                                        self.settings_content_focus =
                                                            entry_index;
                                                    }
                                                    if reset_focused {
                                                        reset_response.scroll_to_me(Some(
                                                            egui::Align::Center,
                                                        ));
                                                    }
                                                    entry_index += 1;
                                                }
                                                if !option.info.is_empty() {
                                                    response.response.on_hover_text(&option.info);
                                                }
                                            });
                                            ui.end_row();
                                        }
                                    });
                                if shown == 0 {
                                    ui.weak("No matching options.");
                                }
                            });
                        }
                    });
                });
                });
            });
        if back {
            self.back_page();
        }

        if reload_themes {
            self.reload_theme_catalog(&ctx);
        }
        if let Some(name) = theme_change {
            self.apply_theme_name(&name, &ctx);
        }

        let options_changed = !changes.is_empty() || !resets.is_empty() || reset_all;
        for key in resets {
            self.host.reset_option(&key);
        }
        for (key, value) in changes {
            self.host.set_option(&key, value);
        }
        if reset_all {
            self.host.options.write().unwrap().reset_all();
        }
        if options_changed {
            self.config.core_options = self
                .host
                .options
                .read()
                .unwrap()
                .overrides
                .clone()
                .into_iter()
                .collect();
            let _ = self.config.save();
        }
        if shader_dirty {
            let _ = self.config.save();
        }

        // Boot-time options (region, BIOS paths, fast boot, renderer, ...) are
        // read by retro_init/retro_load_game. When nothing is running, reinit
        // the core so the next boot uses the new values. While a game is
        // running, the user can use the Restart core button.
        let mut do_restart = restart_core;
        if options_changed && self.screen == Screen::Launcher && !self.loading_game {
            do_restart = true;
        }
        if do_restart {
            self.worker.send(Command::RestartCore);
            self.push_toast(
                if restart_core {
                    "Restarting core…"
                } else {
                    "Applying settings…"
                }
                .into(),
                MessageKind::Info,
                2.0,
            );
        }
    }

    fn apply_theme_name(&mut self, name: &str, ctx: &egui::Context) {
        let Some(theme) = self.themes.iter().find(|theme| theme.name == name).cloned() else {
            return;
        };
        self.ui_theme = theme.apply(ctx);
        self.config.theme = theme.name.clone();
        let _ = self.config.save();
        self.push_toast(format!("Theme: {}", theme.name), MessageKind::Info, 1.5);
    }

    fn reload_theme_catalog(&mut self, ctx: &egui::Context) {
        let (themes, error) = theme::load_catalog();
        self.themes = themes;
        self.theme_error = error;
        if self.themes.is_empty() {
            self.themes.push(Theme::fallback());
        }
        let index = self
            .themes
            .iter()
            .position(|theme| theme.name == self.config.theme)
            .unwrap_or(0);
        let name = self.themes[index].name.clone();
        if name != self.config.theme {
            self.config.theme = name.clone();
            let _ = self.config.save();
        }
        self.apply_theme_name(&name, ctx);
        if let Some(error) = &self.theme_error {
            self.push_toast(error.clone(), MessageKind::Warning, 6.0);
        } else {
            self.push_toast("Themes reloaded".into(), MessageKind::Info, 2.0);
        }
    }

    fn controller_page(&mut self, ui: &mut egui::Ui) {
        let mut dirty = false;
        let mut device_change: Option<(u32, u32)> = None;
        let mut rescan = false;
        let info = self.core_info.clone();
        let host = self.host.clone();

        let ui_theme = self.ui_theme;
        let mut back = false;
        let sdl = &mut self.sdl;
        let config = &mut self.config;

        egui::CentralPanel::default().show(ui, |ui| {
            if theme::page_header(ui, "Controller", &ui_theme) {
                back = true;
            }
            theme::window_body(ui, |ui| {
                    ui.heading("SDL game controllers");
                    let controllers = sdl.controllers().to_vec();

                    ui.horizontal(|ui| {
                        ui.label("Player 1");
                        egui::ComboBox::from_id_salt("controller-window-p1")
                            .width(380.0)
                            .selected_text(player_display_name(sdl, 0))
                            .show_ui(ui, |ui| {
                                if controllers.is_empty() {
                                    ui.weak("No SDL game controllers found");
                                }
                                let other = sdl.player_instance(1);
                                for controller in &controllers {
                                    if Some(controller.instance_id) == other {
                                        continue;
                                    }
                                    let label = controller_label(&controllers, controller);
                                    if ui
                                        .selectable_label(
                                            sdl.player_instance(0)
                                                == Some(controller.instance_id),
                                            label,
                                        )
                                        .clicked()
                                    {
                                        sdl.set_player_instance(
                                            0,
                                            Some(controller.instance_id),
                                        );
                                        config.controller_guid = controller.guid.clone();
                                        dirty = true;
                                    }
                                }
                            });
                    });

                    ui.horizontal(|ui| {
                        ui.label("Player 2");
                        egui::ComboBox::from_id_salt("controller-window-p2")
                            .width(380.0)
                            .selected_text(player_display_name(sdl, 1))
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(
                                        sdl.player_guid(1).is_empty()
                                            && sdl.player_instance(1).is_none(),
                                        "None",
                                    )
                                    .clicked()
                                {
                                    sdl.set_player_instance(1, None);
                                    config.controller_guid_p2.clear();
                                    dirty = true;
                                }
                                let other = sdl.player_instance(0);
                                for controller in &controllers {
                                    if Some(controller.instance_id) == other {
                                        continue;
                                    }
                                    let label = controller_label(&controllers, controller);
                                    if ui
                                        .selectable_label(
                                            sdl.player_instance(1)
                                                == Some(controller.instance_id),
                                            label,
                                        )
                                        .clicked()
                                    {
                                        sdl.set_player_instance(
                                            1,
                                            Some(controller.instance_id),
                                        );
                                        config.controller_guid_p2 = controller.guid.clone();
                                        dirty = true;
                                    }
                                }
                            });
                    });

                    let response = ui.button("Rescan controllers");
                    if response.clicked() {
                        rescan = true;
                    }
                    ui.weak("Player 1 drives the launcher and menus. Player 2 is game-only. PS / Guide opens the in-game menu.");
                    ui.separator();

                    if let Some(info) = &info {
                        for port in 0..PORTS {
                            let Some(port_info) = info.ports.get(port) else {
                                continue;
                            };
                            let current_id = if port == 0 {
                                config.port1_device
                            } else {
                                config.port2_device
                            }
                            .or_else(|| port_info.types.first().map(|(_, id)| *id));
                            let current_name = current_id
                                .and_then(|id| {
                                    port_info
                                        .types
                                        .iter()
                                        .find(|(_, i)| *i == id)
                                        .map(|(n, _)| n.clone())
                                })
                                .unwrap_or_else(|| "Unknown".to_string());
                            ui.horizontal(|ui| {
                                ui.label(if port == 0 {
                                    "Port 1 (Player 1)"
                                } else {
                                    "Port 2 (Player 2)"
                                });
                                egui::ComboBox::from_id_salt(format!(
                                    "device-type-{port}"
                                ))
                                .width(300.0)
                                .selected_text(current_name)
                                .show_ui(ui, |ui| {
                                    for (name, id) in &port_info.types {
                                        if ui
                                            .selectable_label(
                                                Some(*id) == current_id,
                                                name,
                                            )
                                            .clicked()
                                        {
                                            if port == 0 {
                                                config.port1_device = Some(*id);
                                            } else {
                                                config.port2_device = Some(*id);
                                            }
                                            device_change = Some((port as u32, *id));
                                            dirty = true;
                                        }
                                    }
                                });
                            });
                        }
                        if info.ports.len() < PORTS {
                            ui.weak("This core exposes only one controller port.");
                        }
                    }
                    ui.add(
                        egui::Slider::new(&mut config.input.deadzone, 0.0..=0.6)
                            .text("Stick deadzone"),
                    );
                    let response = ui.checkbox(
                        &mut config.input.pause_on_menu,
                        "Pause game while the menu is open",
                    );
                    if response.changed() {
                        dirty = true;
                    }
                    ui.horizontal(|ui| {
                        ui.label("Fallback menu combo:");
                        let response = ui.selectable_label(
                            config.input.menu_button == "guide",
                            "None (PS/Guide only)",
                        );
                        if response.clicked() {
                            config.input.menu_button = "guide".into();
                            dirty = true;
                        }
                        let response = ui.selectable_label(
                            config.input.menu_button == "select_start",
                            "Select + Start",
                        );
                        if response.clicked() {
                            config.input.menu_button = "select_start".into();
                            dirty = true;
                        }
                    });
                    ui.separator();
                    ui.label("Live input");
                    for player in 0..PORTS {
                        ui.monospace(format!(
                            "Player {} buttons: {:016b}   axes: {} {} {} {}",
                            player + 1,
                            host.input.buttons(player) & 0xffff,
                            host.input.axis(player, 0, 0),
                            host.input.axis(player, 0, 1),
                            host.input.axis(player, 1, 0),
                            host.input.axis(player, 1, 1),
                        ));
                        ui.monospace(format!(
                            "Player {} last button: {}",
                            player + 1,
                            sdl.last_button(player)
                        ));
                    }
                });
            });
        if back {
            self.back_page();
        }
        if rescan {
            self.sdl.refresh_controllers();
            dirty = true;
        }
        if let Some((port, id)) = device_change {
            self.port_devices[port as usize] = Some(id);
            let enabled = port == 0 || self.sdl.player_instance(1).is_some();
            if enabled {
                self.worker.send(Command::SetPortDevice(port, id));
                if port == 1 {
                    self.p2_port_active = true;
                }
            }
            dirty = true;
        }
        if dirty {
            self.config.controller_guid = self.sdl.player_guid(0).to_string();
            self.config.controller_guid_p2 = self.sdl.player_guid(1).to_string();
            self.ensure_player2_device();
            let _ = self.config.save();
        }
        self.sync_player2_port();
    }

    fn memory_card_page(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let ui_theme = self.ui_theme;
        let (back, toast) = self.memory_card.page(ui, &ctx, &ui_theme);
        if back {
            self.back_page();
        }
        if self.memory_card.source_dir_dirty {
            self.config.memory_card_source_dir = self.memory_card.source_dir.clone();
            let _ = self.config.save();
            self.memory_card.source_dir_dirty = false;
        }
        if let Some((text, kind)) = toast {
            self.push_toast(text, kind, 4.0);
        }
    }

    fn process_collection_events(&mut self, ctx: &egui::Context) {
        for event in self.collection_worker.try_recv_events() {
            match event {
                CollectionResult::Import {
                    id,
                    kind,
                    result,
                    generation,
                } => {
                    self.collection_imports_pending =
                        self.collection_imports_pending.saturating_sub(1);
                    if self.collection_import_generation.get(&id) != Some(&generation) {
                        continue;
                    }
                    match result {
                        Ok(path) => {
                            let saved = match kind {
                                CollectionImportKind::BoxArt
                                | CollectionImportKind::ScreenshotAsBoxArt => {
                                    self.collection.set_box_art(&id, path)
                                }
                                CollectionImportKind::Screenshot => {
                                    self.collection.add_screenshot(&id, path).map(|_| ())
                                }
                            };
                            match saved {
                                Ok(()) => {
                                    self.clear_collection_textures();
                                    self.refresh_collection_edit_assets_from_store();
                                    let message = match kind {
                                        CollectionImportKind::BoxArt => "Box art imported",
                                        CollectionImportKind::Screenshot => "Screenshot imported",
                                        CollectionImportKind::ScreenshotAsBoxArt => {
                                            "Screenshot copied as box art"
                                        }
                                    };
                                    self.push_toast(message.into(), MessageKind::Info, 3.0);
                                }
                                Err(error) => self.push_toast(
                                    format!("Could not update collection entry: {error:#}"),
                                    MessageKind::Error,
                                    6.0,
                                ),
                            }
                        }
                        Err(error) => self.push_toast(
                            format!("Could not import image: {error:#}"),
                            MessageKind::Error,
                            6.0,
                        ),
                    }
                }
                CollectionResult::Texture { key, result, token } => {
                    if self.collection_texture_pending.get(&key) != Some(&token) {
                        continue;
                    }
                    self.collection_texture_pending.remove(&key);
                    self.collection_worker.cancel_texture(&key);
                    match result {
                        Ok(rgba) => {
                            let size = [rgba.width() as usize, rgba.height() as usize];
                            let texture = ctx.load_texture(
                                format!("collection-{key}"),
                                egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()),
                                egui::TextureOptions::LINEAR,
                            );
                            self.collection_textures.insert(key.clone(), texture);
                            self.collection_texture_order.push_back(key);
                            while self.collection_textures.len() > 48 {
                                if let Some(oldest) = self.collection_texture_order.pop_front() {
                                    self.collection_textures.remove(&oldest);
                                    self.collection_worker.cancel_texture(&oldest);
                                }
                            }
                        }
                        Err(error) => {
                            log::warn!("Could not decode collection texture {key}: {error:#}");
                            self.collection_texture_failed.insert(key);
                        }
                    }
                }
                CollectionResult::Screenshots { result } => match result {
                    Ok(matches) => match self.collection.apply_screenshot_matches(&matches) {
                        Ok(true) => {
                            self.clear_collection_textures();
                            self.refresh_collection_edit_assets_from_store();
                        }
                        Ok(false) => {}
                        Err(error) => self.push_toast(
                            format!("Could not save matched screenshots: {error:#}"),
                            MessageKind::Error,
                            6.0,
                        ),
                    },
                    Err(error) => {
                        self.collection_screenshot_scan_requested = false;
                        self.push_toast(
                            format!("Could not scan screenshots: {error:#}"),
                            MessageKind::Error,
                            6.0,
                        );
                    }
                },
            }
        }
    }

    fn queue_collection_import(&mut self, id: String, kind: CollectionImportKind, source: PathBuf) {
        let generation = *self
            .collection_import_generation
            .entry(id.clone())
            .or_insert(0);
        if self.collection_worker.send(CollectionJob::Import {
            id: id.clone(),
            kind,
            source,
            generation,
        }) {
            self.collection_imports_pending += 1;
        } else {
            self.push_toast(
                format!("Could not start image import for collection entry {id}"),
                MessageKind::Error,
                6.0,
            );
        }
    }

    fn invalidate_collection_imports(&mut self, id: &str) {
        let generation = self
            .collection_import_generation
            .entry(id.to_string())
            .or_insert(0);
        *generation = generation.saturating_add(1);
    }

    fn clear_collection_textures(&mut self) {
        self.collection_worker.cancel_all_textures();
        self.collection_textures.clear();
        self.collection_texture_pending.clear();
        self.collection_texture_failed.clear();
        self.collection_texture_order.clear();
    }

    fn collection_showcase_texture_keys(&self) -> HashSet<String> {
        let mut keys = HashSet::new();
        if self.screen == Screen::CollectionViewer {
            let Some(viewer) = &self.collection_viewer else {
                return keys;
            };
            let Some(entry) = self.collection.entry(&viewer.entry_id) else {
                return keys;
            };
            keys.insert(collection_texture_key(&viewer.screenshot, [1280, 720]));
            let selected = entry
                .screenshots
                .iter()
                .position(|path| path == &viewer.screenshot)
                .unwrap_or(0);
            for index in screenshot_window(
                entry.screenshots.len(),
                selected,
                COLLECTION_SCREENSHOT_STRIP,
            ) {
                if let Some(path) = entry.screenshots.get(index) {
                    if let Some(path) = self.collection.screenshot_thumbnail(entry, path) {
                        keys.insert(collection_texture_key(&path, [320, 180]));
                    }
                }
            }
            return keys;
        }

        if self.screen == Screen::CollectionEdit {
            let Some(edit) = &self.collection_edit else {
                return keys;
            };
            if let Some(path) = self.collection.box_art_for(&edit.entry) {
                keys.insert(collection_texture_key(&path, [512, 512]));
            }
            for index in screenshot_window(
                edit.entry.screenshots.len(),
                edit.screenshot_selected,
                COLLECTION_EDITOR_SCREENSHOT_STRIP,
            ) {
                if let Some(path) = edit.entry.screenshots.get(index) {
                    if let Some(path) = self.collection.screenshot_thumbnail(&edit.entry, path) {
                        keys.insert(collection_texture_key(&path, [640, 360]));
                    }
                }
            }
            return keys;
        }

        let entries = self.collection.entries();
        for delta in -1..=1 {
            let index = next_collection_index(entries.len(), self.collection_selected, delta);
            if let Some(entry) = entries.get(index) {
                if let Some(path) = self.collection.artwork_for(entry) {
                    keys.insert(collection_texture_key(&path, [768, 768]));
                }
            }
        }
        if let Some(entry) = self.collection_selected_entry() {
            for index in screenshot_window(
                entry.screenshots.len(),
                self.collection_screenshot_selected,
                COLLECTION_SCREENSHOT_STRIP,
            ) {
                if let Some(path) = entry.screenshots.get(index) {
                    if let Some(path) = self.collection.screenshot_thumbnail(&entry, path) {
                        keys.insert(collection_texture_key(&path, [320, 180]));
                    }
                }
            }
        }
        keys
    }

    fn prune_collection_texture_cache(&mut self) {
        let visible = self.collection_showcase_texture_keys();
        let cancelled: Vec<String> = self
            .collection_texture_pending
            .keys()
            .filter(|key| !visible.contains(*key))
            .cloned()
            .collect();
        for key in cancelled {
            self.collection_worker.cancel_texture(&key);
        }
        self.collection_textures
            .retain(|key, _| visible.contains(key));
        self.collection_texture_pending
            .retain(|key, _| visible.contains(key));
        self.collection_texture_failed
            .retain(|key| visible.contains(key));
        self.collection_texture_order
            .retain(|key| visible.contains(key) && self.collection_textures.contains_key(key));
    }

    fn select_collection_id(&mut self, id: &str) {
        let Some(index) = self
            .collection
            .entries()
            .iter()
            .position(|entry| entry.id == id)
        else {
            return;
        };
        self.collection_selected = index;
        self.collection_focus = CollectionFocus::Showcase;
        self.reset_collection_screenshot_selection();
        self.prune_collection_texture_cache();
    }

    fn reset_collection_screenshot_selection(&mut self) {
        self.collection_screenshot_selected = 0;
        self.collection_viewer = None;
    }

    fn collection_selected_entry(&self) -> Option<GameEntry> {
        self.collection
            .entries()
            .get(self.collection_selected)
            .cloned()
    }

    fn change_collection_selection(&mut self, delta: i32) {
        let total = self.collection.entries().len();
        let next = next_collection_index(total, self.collection_selected, delta);
        if next == self.collection_selected {
            return;
        }
        self.collection_transition_direction = delta.signum() as f32;
        self.collection_transition_started = Instant::now();
        self.collection_selected = next;
        self.collection_focus = CollectionFocus::Showcase;
        self.reset_collection_screenshot_selection();
        self.prune_collection_texture_cache();
    }

    fn cycle_collection_screenshot(&mut self, delta: i32) {
        let Some(entry) = self.collection_selected_entry() else {
            return;
        };
        if entry.screenshots.is_empty() {
            return;
        }
        self.collection_screenshot_selected = next_collection_index(
            entry.screenshots.len(),
            self.collection_screenshot_selected,
            delta,
        );
        self.collection_focus = CollectionFocus::Screenshot(self.collection_screenshot_selected);
        self.prune_collection_texture_cache();
    }

    fn launch_collection_entry(&mut self, entry: &GameEntry) {
        if !entry.is_available() {
            self.push_toast(
                format!("Game file is missing: {}", entry.path),
                MessageKind::Warning,
                4.0,
            );
            return;
        }
        self.config.last_game = entry.path.clone();
        let _ = self.config.save();
        self.start_game();
    }

    fn open_collection_editor(&mut self) {
        let Some(entry) = self.collection_selected_entry() else {
            return;
        };
        let screenshot_selected = self
            .collection_screenshot_selected
            .min(entry.screenshots.len().saturating_sub(1));
        self.collection_edit = Some(CollectionEditState {
            entry,
            focus: 0,
            screenshot_selected,
        });
        self.collection_focus = CollectionFocus::Action(2);
        self.open_page(Screen::CollectionEdit);
    }

    fn handle_collection_nav(&mut self, nav: NavAction, _ctx: &egui::Context) {
        let has_entries = !self.collection.entries().is_empty();
        let screenshot_count = self
            .collection_selected_entry()
            .map(|entry| entry.screenshots.len())
            .unwrap_or(0);
        match nav {
            NavAction::PrevTab => self.change_collection_selection(-COLLECTION_JUMP),
            NavAction::NextTab => self.change_collection_selection(COLLECTION_JUMP),
            NavAction::Cancel => self.back_page(),
            NavAction::Edit => self.open_collection_editor(),
            NavAction::Confirm => match self.collection_focus {
                CollectionFocus::AddGame => self.open_collection_game_browser(),
                CollectionFocus::Showcase => {
                    if let Some(entry) = self.collection_selected_entry() {
                        self.launch_collection_entry(&entry);
                    }
                }
                CollectionFocus::Action(index) => {
                    if let Some(action) = COLLECTION_ACTIONS.get(index).copied() {
                        self.activate_collection_action(action);
                    }
                }
                CollectionFocus::Screenshot(index) => {
                    if let Some(entry) = self.collection_selected_entry() {
                        if let Some(path) = entry.screenshots.get(index).cloned() {
                            self.open_collection_viewer(&entry.id, path);
                        }
                    }
                }
            },
            NavAction::Up => match self.collection_focus {
                CollectionFocus::AddGame => {}
                CollectionFocus::Showcase => self.collection_focus = CollectionFocus::AddGame,
                CollectionFocus::Action(_) => self.collection_focus = CollectionFocus::Showcase,
                CollectionFocus::Screenshot(_) => {
                    self.collection_focus = CollectionFocus::Action(COLLECTION_ACTIONS.len() - 1);
                }
            },
            NavAction::Down => match self.collection_focus {
                CollectionFocus::AddGame if has_entries => {
                    self.collection_focus = CollectionFocus::Showcase;
                }
                CollectionFocus::Showcase if has_entries => {
                    self.collection_focus = CollectionFocus::Action(0);
                }
                CollectionFocus::Action(index) if index + 1 < COLLECTION_ACTIONS.len() => {
                    self.collection_focus = CollectionFocus::Action(index + 1);
                }
                CollectionFocus::Action(index) if screenshot_count > 0 => {
                    self.collection_focus =
                        CollectionFocus::Screenshot(self.collection_screenshot_selected);
                }
                CollectionFocus::Action(_) => {}
                CollectionFocus::Screenshot(_)
                | CollectionFocus::Showcase
                | CollectionFocus::AddGame => {}
            },
            NavAction::Left | NavAction::Right => {
                let delta = if nav == NavAction::Left { -1 } else { 1 };
                if matches!(self.collection_focus, CollectionFocus::Screenshot(_))
                    && screenshot_count > 0
                {
                    self.cycle_collection_screenshot(delta);
                } else {
                    self.change_collection_selection(delta);
                }
            }
        }
    }

    fn activate_collection_action(&mut self, action: CollectionAction) {
        let Some(entry) = self.collection_selected_entry() else {
            return;
        };
        match action {
            CollectionAction::Launch => self.launch_collection_entry(&entry),
            CollectionAction::Screenshots => {
                if let Some(path) = entry
                    .screenshots
                    .get(self.collection_screenshot_selected)
                    .or_else(|| entry.screenshots.first())
                    .cloned()
                {
                    self.open_collection_viewer(&entry.id, path);
                } else {
                    self.open_collection_image_browser(BrowsePurpose::CollectionScreenshot(
                        entry.id,
                    ));
                }
            }
            CollectionAction::Edit => self.open_collection_editor(),
        }
    }

    fn open_collection_viewer(&mut self, entry_id: &str, screenshot: PathBuf) {
        if let Some(index) = self.collection.entry(entry_id).and_then(|entry| {
            entry
                .screenshots
                .iter()
                .position(|path| path == &screenshot)
        }) {
            self.collection_screenshot_selected = index;
        }
        self.collection_viewer = Some(CollectionViewerState {
            entry_id: entry_id.to_string(),
            screenshot,
        });
        self.open_page(Screen::CollectionViewer);
    }

    fn handle_collection_viewer_nav(&mut self, nav: NavAction) {
        let Some(viewer) = self.collection_viewer.as_ref() else {
            self.collection_viewer = None;
            self.back_page();
            return;
        };
        let Some(entry) = self.collection.entry(&viewer.entry_id) else {
            self.collection_viewer = None;
            self.back_page();
            return;
        };
        match nav {
            NavAction::Left | NavAction::Right => {
                let delta = if nav == NavAction::Left { -1 } else { 1 };
                let index = next_collection_index(
                    entry.screenshots.len(),
                    self.collection_screenshot_selected,
                    delta,
                );
                if let Some(path) = entry.screenshots.get(index).cloned() {
                    self.collection_screenshot_selected = index;
                    self.collection_viewer = Some(CollectionViewerState {
                        entry_id: viewer.entry_id.clone(),
                        screenshot: path,
                    });
                    self.prune_collection_texture_cache();
                }
            }
            NavAction::Cancel => {
                self.collection_viewer = None;
                self.back_page();
            }
            NavAction::PrevTab => {
                let index = self
                    .collection_screenshot_selected
                    .saturating_sub(COLLECTION_JUMP as usize);
                if let Some(path) = entry.screenshots.get(index).cloned() {
                    self.collection_screenshot_selected = index;
                    self.collection_viewer = Some(CollectionViewerState {
                        entry_id: viewer.entry_id.clone(),
                        screenshot: path,
                    });
                    self.prune_collection_texture_cache();
                }
            }
            NavAction::NextTab => {
                let index = (self.collection_screenshot_selected + COLLECTION_JUMP as usize)
                    .min(entry.screenshots.len().saturating_sub(1));
                if let Some(path) = entry.screenshots.get(index).cloned() {
                    self.collection_screenshot_selected = index;
                    self.collection_viewer = Some(CollectionViewerState {
                        entry_id: viewer.entry_id.clone(),
                        screenshot: path,
                    });
                    self.prune_collection_texture_cache();
                }
            }
            NavAction::Confirm | NavAction::Edit | NavAction::Up | NavAction::Down => {}
        }
    }

    fn handle_collection_edit_nav(&mut self, nav: NavAction, ctx: &egui::Context) {
        let Some(edit) = self.collection_edit.as_mut() else {
            self.back_page();
            return;
        };
        match nav {
            NavAction::Up => edit.focus = (edit.focus + 9) % 10,
            NavAction::Down => edit.focus = (edit.focus + 1) % 10,
            NavAction::Left | NavAction::Right => {
                if edit.focus == 3 {
                    let delta = if nav == NavAction::Left { -1 } else { 1 };
                    edit.entry.rating = cycle_rating(edit.entry.rating, delta);
                } else if edit.focus == 7 && !edit.entry.screenshots.is_empty() {
                    let delta = if nav == NavAction::Left { -1 } else { 1 };
                    edit.screenshot_selected = next_collection_index(
                        edit.entry.screenshots.len(),
                        edit.screenshot_selected,
                        delta,
                    );
                }
            }
            NavAction::Confirm => {
                let action = match edit.focus {
                    0..=2 => None,
                    3 => {
                        edit.entry.rating = cycle_rating(edit.entry.rating, 1);
                        None
                    }
                    4 => Some(CollectionEditAction::ChooseBoxArt),
                    5 => Some(CollectionEditAction::RemoveBoxArt),
                    6 => Some(CollectionEditAction::UseScreenshotAsBoxArt),
                    7 => Some(CollectionEditAction::AddScreenshots),
                    8 => Some(CollectionEditAction::Save),
                    _ => Some(CollectionEditAction::Cancel),
                };
                if let Some(action) = action {
                    self.activate_collection_edit_action(action, ctx);
                }
            }
            NavAction::Cancel => {
                self.collection_edit = None;
                self.back_page();
            }
            NavAction::PrevTab | NavAction::NextTab | NavAction::Edit => {}
        }
        self.prune_collection_texture_cache();
    }

    fn activate_collection_edit_action(
        &mut self,
        action: CollectionEditAction,
        ctx: &egui::Context,
    ) {
        let Some(edit) = self.collection_edit.as_ref() else {
            return;
        };
        let id = edit.entry.id.clone();
        match action {
            CollectionEditAction::ChooseBoxArt => {
                self.open_collection_image_browser(BrowsePurpose::CollectionBoxArt(id));
            }
            CollectionEditAction::RemoveBoxArt => {
                if let Err(error) = self.collection.remove_box_art(&id) {
                    self.push_toast(
                        format!("Could not remove box art: {error:#}"),
                        MessageKind::Error,
                        6.0,
                    );
                } else {
                    self.invalidate_collection_imports(&id);
                    self.clear_collection_textures();
                }
            }
            CollectionEditAction::UseScreenshotAsBoxArt => {
                let Some(screenshot) = edit
                    .entry
                    .screenshots
                    .get(edit.screenshot_selected)
                    .or_else(|| edit.entry.screenshots.first())
                    .cloned()
                else {
                    self.push_toast(
                        "Add a screenshot before using it as box art".into(),
                        MessageKind::Warning,
                        3.0,
                    );
                    return;
                };
                self.queue_collection_import(
                    id,
                    CollectionImportKind::ScreenshotAsBoxArt,
                    screenshot,
                );
                self.push_toast(
                    "Copying screenshot as box art…".into(),
                    MessageKind::Info,
                    3.0,
                );
            }
            CollectionEditAction::AddScreenshots => {
                self.open_collection_image_browser(BrowsePurpose::CollectionScreenshot(id));
            }
            CollectionEditAction::Save => {
                let mut entry = edit.entry.clone();
                entry.title = entry.title.trim().to_string();
                if entry.title.is_empty() {
                    self.push_toast(
                        "Game title cannot be empty".into(),
                        MessageKind::Warning,
                        3.0,
                    );
                    return;
                }
                match self.collection.update_entry(entry) {
                    Ok(()) => {
                        self.clear_collection_textures();
                        self.collection_edit = None;
                        self.select_collection_id(&id);
                        self.collection_screenshot_scan_requested = false;
                        self.request_collection_screenshot_scan();
                        self.push_toast("Collection entry saved".into(), MessageKind::Info, 3.0);
                        self.back_page();
                    }
                    Err(error) => self.push_toast(
                        format!("Could not save collection entry: {error:#}"),
                        MessageKind::Error,
                        6.0,
                    ),
                }
            }
            CollectionEditAction::Cancel => {
                self.collection_edit = None;
                self.back_page();
            }
        }
        let _ = ctx;
    }

    fn collection_texture(
        &mut self,
        _ctx: &egui::Context,
        path: &Path,
        max_size: [u32; 2],
    ) -> Option<egui::TextureHandle> {
        let key = collection_texture_key(path, max_size);
        if let Some(texture) = self.collection_textures.get(&key) {
            if let Some(index) = self
                .collection_texture_order
                .iter()
                .position(|queued| queued == &key)
            {
                self.collection_texture_order.remove(index);
            }
            self.collection_texture_order.push_back(key);
            return Some(texture.clone());
        }
        if self.collection_texture_pending.contains_key(&key)
            || self.collection_texture_failed.contains(&key)
        {
            return None;
        }
        if let Some(token) =
            self.collection_worker
                .register_texture(key.clone(), path.to_path_buf(), max_size)
        {
            self.collection_texture_pending.insert(key, token);
        }
        None
    }

    fn collection_rating_texture(
        &mut self,
        ctx: &egui::Context,
        rating: Rating,
    ) -> Option<egui::TextureHandle> {
        if let Some(texture) = self.collection_rating_textures.get(&rating) {
            return Some(texture.clone());
        }
        let image = image::load_from_memory(rating.image_bytes()).ok()?;
        let rgba = image.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        let texture = ctx.load_texture(
            format!("collection-rating-{}", rating.short_label()),
            egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()),
            egui::TextureOptions::LINEAR,
        );
        self.collection_rating_textures
            .insert(rating, texture.clone());
        Some(texture)
    }

    fn collection_page(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let total = self.collection.entries().len();
        if total == 0 {
            self.collection_selected = 0;
            self.collection_focus = CollectionFocus::AddGame;
        } else {
            self.collection_selected = self.collection_selected.min(total - 1);
        }
        self.prune_collection_texture_cache();
        let selected_entry = self.collection_selected_entry();
        let mut back = false;
        let mut add_game = false;
        let mut game_delta = 0i32;
        let mut screenshot_delta = 0i32;
        let mut action_index = None;
        let mut clicked_screenshot = None;

        egui::CentralPanel::default().show(ui, |ui| {
            if theme::page_header(ui, "Game Collection", &self.ui_theme) {
                back = true;
            }
            theme::window_body(ui, |ui| {
                ui.horizontal(|ui| {
                    let focused = self.collection_focus == CollectionFocus::AddGame;
                    let response = ui.button("Add game…");
                    focus_ring(ui, response.rect, focused, &self.ui_theme);
                    if response.clicked() {
                        self.collection_focus = CollectionFocus::AddGame;
                        add_game = true;
                    }
                    if total > 0 {
                        ui.weak(format!(
                            "{} / {}",
                            self.collection_selected + 1,
                            total
                        ));
                    } else {
                        ui.weak("0 games");
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add_enabled(total > 1, egui::Button::new("Next ›")).clicked() {
                            game_delta = 1;
                        }
                        if ui.add_enabled(total > 1, egui::Button::new("‹ Prev")).clicked() {
                            game_delta = -1;
                        }
                    });
                });
                ui.separator();

                let Some(entry) = selected_entry else {
                    ui.vertical_centered(|ui| {
                        ui.add_space(110.0);
                        ui.heading("Your collection is empty");
                        ui.weak("Play a game or use Add game… to create your first entry.");
                        ui.add_space(18.0);
                        let response = ui.button("Add game…");
                        focus_ring(
                            ui,
                            response.rect,
                            self.collection_focus == CollectionFocus::AddGame,
                            &self.ui_theme,
                        );
                        if response.clicked() {
                            add_game = true;
                        }
                    });
                    controller_hint(
                        ui,
                        "Cross: add game  ·  Circle/Menu: back",
                        &self.ui_theme,
                    );
                    return;
                };

                let stage_height = (ui.available_height() - 176.0).max(240.0);
                let stage_width = (ui.available_width() * 0.46).clamp(340.0, 600.0);
                ui.horizontal_top(|ui| {
                    let (_, stage_rect) =
                        ui.allocate_space(egui::vec2(stage_width, stage_height));
                    let art = self
                        .collection
                        .artwork_for(&entry)
                        .and_then(|path| self.collection_texture(&ctx, &path, [768, 768]));
                    let progress = transition_progress(
                        self.collection_transition_started,
                        Instant::now(),
                    );
                    let stage_response = collection_view::draw_stage(
                        ui,
                        stage_rect,
                        &entry.title,
                        art.as_ref(),
                        self.collection_focus == CollectionFocus::Showcase,
                        &self.ui_theme,
                        StageMotion {
                            progress,
                            direction: self.collection_transition_direction,
                            time: self.collection_transition_started.elapsed().as_secs_f32(),
                        },
                    );
                    if stage_response.clicked() {
                        self.collection_focus = CollectionFocus::Showcase;
                    }
                    if total > 1 {
                        let nav_width = 54.0;
                        let nav_height = 72.0;
                        let left_rect = egui::Rect::from_center_size(
                            stage_rect.left_center() + egui::vec2(nav_width / 2.0 + 5.0, 0.0),
                            egui::vec2(nav_width, nav_height),
                        );
                        let right_rect = egui::Rect::from_center_size(
                            stage_rect.right_center() - egui::vec2(nav_width / 2.0 + 5.0, 0.0),
                            egui::vec2(nav_width, nav_height),
                        );
                        for (rect, label, delta, id) in [
                            (left_rect, "‹", -1, "collection-prev"),
                            (right_rect, "›", 1, "collection-next"),
                        ] {
                            let response = ui.interact(
                                rect,
                                ui.id().with(id),
                                egui::Sense::click(),
                            );
                            if response.hovered() {
                                ui.painter().rect_filled(
                                    rect,
                                    egui::CornerRadius::same(10),
                                    self.ui_theme.hover,
                                );
                            }
                            ui.painter().text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                label,
                                egui::FontId::proportional(34.0),
                                self.ui_theme.text,
                            );
                            if response.clicked() {
                                game_delta = delta;
                            }
                        }
                    }

                    let panel_width = (ui.max_rect().right() - stage_rect.right() - 14.0).max(340.0);
                    let panel_rect = egui::Rect::from_min_size(
                        stage_rect.right_top() + egui::vec2(14.0, 0.0),
                        egui::vec2(panel_width, stage_height),
                    );
                    ui.painter().rect_filled(
                        panel_rect,
                        egui::CornerRadius::same(14),
                        with_alpha(self.ui_theme.surface, 238),
                    );
                    ui.painter().rect_stroke(
                        panel_rect,
                        egui::CornerRadius::same(14),
                        egui::Stroke::new(1.0, self.ui_theme.border),
                        egui::StrokeKind::Inside,
                    );
                    let mut panel_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .layout(egui::Layout::top_down(egui::Align::Min))
                            .max_rect(panel_rect.shrink(18.0)),
                    );
                    panel_ui.spacing_mut().item_spacing.y = 6.0;
                    panel_ui.set_width((panel_width - 36.0).max(240.0));
                    {
                        let ui = &mut panel_ui;
                        let content_height = (stage_height - 192.0).max(68.0);
                        egui::ScrollArea::vertical()
                            .id_salt("collection-showcase-panel")
                            .max_height(content_height)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&entry.title)
                                            .heading()
                                            .color(self.ui_theme.text),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Wrap),
                                );
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        if !entry.release_date.is_empty() {
                                            ui.weak(&entry.release_date);
                                        }
                                        if let Some(rating) = entry.rating {
                                            ui.weak(rating.label());
                                        }
                                    });
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if let Some(rating) = entry.rating {
                                                if let Some(texture) =
                                                    self.collection_rating_texture(&ctx, rating)
                                                {
                                                    let (_, rect) = ui
                                                        .allocate_space(rating_badge_size(42.0));
                                                    paint_texture_fit(ui, &texture, rect);
                                                }
                                            }
                                        },
                                    );
                                });
                                ui.separator();
                                let description = if entry.description.is_empty() {
                                    "No description yet. Edit this entry to add one.".to_string()
                                } else {
                                    entry.description.clone()
                                };
                                ui.add(
                                    egui::Label::new(description)
                                        .wrap_mode(egui::TextWrapMode::Wrap),
                                );
                                ui.add_space(8.0);
                                if entry.play_count > 0 {
                                    ui.weak(format!("Played {} time(s)", entry.play_count));
                                }
                                if let Some(last_played) = entry.last_played {
                                    if let Some(time) =
                                        chrono::DateTime::from_timestamp(last_played, 0)
                                    {
                                        ui.weak(format!(
                                            "Last played: {}",
                                            time.format("%Y-%m-%d")
                                        ));
                                    }
                                }
                            });
                        ui.add_space(6.0);
                        for (index, action) in COLLECTION_ACTIONS.iter().copied().enumerate() {
                            let focused =
                                self.collection_focus == CollectionFocus::Action(index);
                            let label = match action {
                                CollectionAction::Launch => "Launch",
                                CollectionAction::Screenshots
                                    if entry.screenshots.is_empty() =>
                                {
                                    "Add screenshots…"
                                }
                                CollectionAction::Screenshots => "Screenshots",
                                CollectionAction::Edit => "Edit",
                            };
                            let response = ui.add_sized(
                                egui::vec2((panel_width - 36.0).max(220.0), 46.0),
                                egui::Button::new(label),
                            );
                            focus_ring(ui, response.rect, focused, &self.ui_theme);
                            if response.clicked() {
                                self.collection_focus = CollectionFocus::Action(index);
                                action_index = Some(index);
                            }
                        }
                    }
                });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Screenshots")
                            .strong()
                            .color(self.ui_theme.text),
                    );
                    ui.weak(format!("{}", entry.screenshots.len()));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if entry.screenshots.len() > COLLECTION_SCREENSHOT_STRIP {
                            if ui.small_button("›").clicked() {
                                screenshot_delta = 1;
                            }
                            if ui.small_button("‹").clicked() {
                                screenshot_delta = -1;
                            }
                        }
                    });
                });
                if entry.screenshots.is_empty() {
                    ui.weak("No screenshots yet. Use Add screenshots… to import them.");
                } else {
                    ui.horizontal(|ui| {
                        for index in screenshot_window(
                            entry.screenshots.len(),
                            self.collection_screenshot_selected,
                            COLLECTION_SCREENSHOT_STRIP,
                        ) {
                            let Some(path) = entry.screenshots.get(index) else {
                                continue;
                            };
                            let thumbnail = self
                                .collection
                                .screenshot_thumbnail(&entry, path);
                            let texture = thumbnail
                                .as_ref()
                                .and_then(|path| self.collection_texture(&ctx, path, [320, 180]));
                            let (_, rect) = ui.allocate_space(egui::vec2(132.0, 76.0));
                            let response = ui.interact(
                                rect,
                                ui.id().with(("collection-screenshot", index)),
                                egui::Sense::click(),
                            );
                            ui.painter().rect_filled(
                                rect,
                                egui::CornerRadius::same(7),
                                self.ui_theme.surface2,
                            );
                            if let Some(texture) = texture {
                                paint_texture_fit(ui, &texture, rect);
                            } else if thumbnail.is_none() {
                                ui.painter().text(
                                    rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    "Missing",
                                    egui::FontId::proportional(14.0),
                                    self.ui_theme.muted,
                                );
                            }
                            let focused = self.collection_focus == CollectionFocus::Screenshot(index);
                            ui.painter().rect_stroke(
                                rect,
                                egui::CornerRadius::same(7),
                                egui::Stroke::new(
                                    if focused { 3.0 } else { 1.0 },
                                    if focused { self.ui_theme.accent } else { self.ui_theme.border },
                                ),
                                egui::StrokeKind::Inside,
                            );
                            if response.clicked() {
                                clicked_screenshot = Some((entry.id.clone(), path.clone()));
                            }
                        }
                    });
                }
                controller_hint(
                    ui,
                    "Left/Right: game  ·  LB/RB: jump  ·  Cross: launch  ·  Square/Y: edit  ·  Circle: back",
                    &self.ui_theme,
                );
            });
        });

        if back {
            self.back_page();
            return;
        }
        if game_delta != 0 {
            self.change_collection_selection(game_delta);
        }
        if screenshot_delta != 0 {
            self.cycle_collection_screenshot(screenshot_delta);
        }
        if let Some((id, path)) = clicked_screenshot {
            self.open_collection_viewer(&id, path);
            return;
        }
        if add_game {
            self.open_collection_game_browser();
        } else if let Some(index) = action_index {
            if let Some(action) = COLLECTION_ACTIONS.get(index).copied() {
                self.activate_collection_action(action);
            }
        }
    }

    fn collection_viewer_page(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let Some(viewer) = self.collection_viewer.clone() else {
            self.back_page();
            return;
        };
        let Some(entry) = self.collection.entry(&viewer.entry_id).cloned() else {
            self.collection_viewer = None;
            self.back_page();
            return;
        };
        if !entry.screenshots.contains(&viewer.screenshot) {
            self.collection_viewer = None;
            self.back_page();
            return;
        }
        self.prune_collection_texture_cache();
        let selected = entry
            .screenshots
            .iter()
            .position(|path| path == &viewer.screenshot)
            .unwrap_or(0);
        let mut back = false;
        let mut delta = 0i32;
        let mut clicked = None;

        egui::CentralPanel::default().show(ui, |ui| {
            if theme::page_header(ui, "Screenshots", &self.ui_theme) {
                back = true;
            }
            theme::window_body(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(&entry.title)
                            .strong()
                            .color(self.ui_theme.text),
                    );
                    ui.weak(format!("{} / {}", selected + 1, entry.screenshots.len()));
                });
                ui.separator();
                let image_height = (ui.available_height() - 154.0).max(220.0);
                let (_, image_rect) =
                    ui.allocate_space(egui::vec2(ui.available_width(), image_height));
                ui.painter().rect_filled(
                    image_rect,
                    egui::CornerRadius::same(10),
                    self.ui_theme.surface2,
                );
                let texture_key = collection_texture_key(&viewer.screenshot, [1280, 720]);
                let texture_failed = self.collection_texture_failed.contains(&texture_key);
                let texture = self.collection_texture(&ctx, &viewer.screenshot, [1280, 720]);
                if let Some(texture) = texture {
                    paint_texture_fit(ui, &texture, image_rect);
                } else {
                    ui.painter().text(
                        image_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        if texture_failed {
                            "Could not load screenshot"
                        } else {
                            "Loading screenshot…"
                        },
                        egui::FontId::proportional(22.0),
                        self.ui_theme.muted,
                    );
                }
                if entry.screenshots.len() > 1 {
                    for (rect, label, step, id) in [
                        (
                            egui::Rect::from_center_size(
                                image_rect.left_center() + egui::vec2(34.0, 0.0),
                                egui::vec2(58.0, 78.0),
                            ),
                            "‹",
                            -1,
                            "viewer-prev",
                        ),
                        (
                            egui::Rect::from_center_size(
                                image_rect.right_center() - egui::vec2(34.0, 0.0),
                                egui::vec2(58.0, 78.0),
                            ),
                            "›",
                            1,
                            "viewer-next",
                        ),
                    ] {
                        let response = ui.interact(rect, ui.id().with(id), egui::Sense::click());
                        if response.hovered() {
                            ui.painter().rect_filled(
                                rect,
                                egui::CornerRadius::same(10),
                                self.ui_theme.hover,
                            );
                        }
                        ui.painter().text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            label,
                            egui::FontId::proportional(34.0),
                            self.ui_theme.text,
                        );
                        if response.clicked() {
                            delta = step;
                        }
                    }
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    for index in screenshot_window(
                        entry.screenshots.len(),
                        selected,
                        COLLECTION_SCREENSHOT_STRIP,
                    ) {
                        let Some(path) = entry.screenshots.get(index) else {
                            continue;
                        };
                        let thumbnail = self.collection.screenshot_thumbnail(&entry, path);
                        let texture = thumbnail
                            .as_ref()
                            .and_then(|path| self.collection_texture(&ctx, path, [320, 180]));
                        let (_, rect) = ui.allocate_space(egui::vec2(132.0, 76.0));
                        let response = ui.interact(
                            rect,
                            ui.id().with(("viewer-screenshot", index)),
                            egui::Sense::click(),
                        );
                        ui.painter().rect_filled(
                            rect,
                            egui::CornerRadius::same(7),
                            self.ui_theme.surface2,
                        );
                        if let Some(texture) = texture {
                            paint_texture_fit(ui, &texture, rect);
                        } else if thumbnail.is_none() {
                            ui.painter().text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "Missing",
                                egui::FontId::proportional(14.0),
                                self.ui_theme.muted,
                            );
                        }
                        ui.painter().rect_stroke(
                            rect,
                            egui::CornerRadius::same(7),
                            egui::Stroke::new(
                                if index == selected { 3.0 } else { 1.0 },
                                if index == selected {
                                    self.ui_theme.accent
                                } else {
                                    self.ui_theme.border
                                },
                            ),
                            egui::StrokeKind::Inside,
                        );
                        if response.clicked() {
                            clicked = Some(path.clone());
                        }
                    }
                });
                controller_hint(
                    ui,
                    "Left/Right: screenshot  ·  LB/RB: jump  ·  Circle/Menu: collection",
                    &self.ui_theme,
                );
            });
        });

        if back {
            self.collection_viewer = None;
            self.back_page();
            return;
        }
        if delta != 0 {
            let index = next_collection_index(entry.screenshots.len(), selected, delta);
            if let Some(path) = entry.screenshots.get(index).cloned() {
                self.collection_screenshot_selected = index;
                self.collection_viewer = Some(CollectionViewerState {
                    entry_id: entry.id,
                    screenshot: path,
                });
                self.prune_collection_texture_cache();
            }
        } else if let Some(path) = clicked {
            self.collection_screenshot_selected = entry
                .screenshots
                .iter()
                .position(|candidate| candidate == &path)
                .unwrap_or(selected);
            self.collection_viewer = Some(CollectionViewerState {
                entry_id: entry.id,
                screenshot: path,
            });
            self.prune_collection_texture_cache();
        }
    }

    fn collection_edit_page(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if let Some(edit) = self.collection_edit.as_mut() {
            edit.screenshot_selected = edit
                .screenshot_selected
                .min(edit.entry.screenshots.len().saturating_sub(1));
        }
        self.prune_collection_texture_cache();
        let Some(mut edit) = self.collection_edit.take() else {
            self.back_page();
            return;
        };
        let (dropped, hover_pos, hovering_files) = ctx.input(|input| {
            (
                input.raw.dropped_files.clone(),
                input.pointer.hover_pos(),
                !input.raw.hovered_files.is_empty(),
            )
        });
        let mut back = false;
        let mut action = None;
        let mut remove_screenshot = None;
        let mut screenshot_delta = 0i32;
        let mut box_drop_rect = None;
        let mut screenshot_drop_rect = None;

        egui::CentralPanel::default().show(ui, |ui| {
            if theme::page_header(ui, "Edit collection entry", &self.ui_theme) {
                back = true;
            }
            theme::window_body(ui, |ui| {
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(300.0);
                        let art = self
                            .collection
                            .box_art_for(&edit.entry)
                            .and_then(|path| self.collection_texture(&ctx, &path, [512, 512]));
                        let (_, preview) = ui.allocate_space(egui::vec2(280.0, 320.0));
                        box_drop_rect = Some(preview);
                        ui.painter().rect_filled(
                            preview,
                            egui::CornerRadius::same(8),
                            self.ui_theme.surface2,
                        );
                        if hovering_files
                            && hover_pos.is_some_and(|position| preview.contains(position))
                        {
                            ui.painter().rect_stroke(
                                preview,
                                egui::CornerRadius::same(8),
                                egui::Stroke::new(3.0, self.ui_theme.accent),
                                egui::StrokeKind::Inside,
                            );
                        }
                        if let Some(texture) = art {
                            paint_texture_fit(ui, &texture, preview);
                        } else {
                            ui.painter().text(
                                preview.center(),
                                egui::Align2::CENTER_CENTER,
                                "No box art",
                                egui::FontId::proportional(20.0),
                                self.ui_theme.muted,
                            );
                        }
                        let focused = edit.focus == 4;
                        let response = ui.button("Choose box art…");
                        focus_ring(ui, response.rect, focused, &self.ui_theme);
                        if response.clicked() {
                            edit.focus = 4;
                            action = Some(CollectionEditAction::ChooseBoxArt);
                        }
                        let focused = edit.focus == 5;
                        let response = ui.button("Remove box art");
                        focus_ring(ui, response.rect, focused, &self.ui_theme);
                        if response.clicked() {
                            edit.focus = 5;
                            action = Some(CollectionEditAction::RemoveBoxArt);
                        }
                        let focused = edit.focus == 6;
                        let response = ui.button("Use screenshot as box art");
                        focus_ring(ui, response.rect, focused, &self.ui_theme);
                        if response.clicked() {
                            edit.focus = 6;
                            action = Some(CollectionEditAction::UseScreenshotAsBoxArt);
                        }
                        ui.weak("Drop on the artwork to replace box art. Drop on Screenshots to add shots.");
                    });
                    ui.separator();
                    ui.vertical(|ui| {
                        ui.set_min_width(520.0);
                        let response = ui.add(
                            egui::TextEdit::singleline(&mut edit.entry.title)
                                .hint_text("Game title")
                                .desired_width(500.0),
                        );
                        focus_ring(ui, response.rect, edit.focus == 0, &self.ui_theme);
                        if response.clicked() {
                            edit.focus = 0;
                        }
                        let response = ui.add(
                            egui::TextEdit::singleline(&mut edit.entry.release_date)
                                .hint_text("Release date (YYYY-MM-DD)")
                                .desired_width(260.0),
                        );
                        focus_ring(ui, response.rect, edit.focus == 1, &self.ui_theme);
                        if response.clicked() {
                            edit.focus = 1;
                        }
                        let response = ui.add(
                            egui::TextEdit::multiline(&mut edit.entry.description)
                                .hint_text("Short description")
                                .desired_width(600.0)
                                .desired_rows(3),
                        );
                        focus_ring(ui, response.rect, edit.focus == 2, &self.ui_theme);
                        if response.clicked() {
                            edit.focus = 2;
                        }
                        ui.horizontal(|ui| {
                            ui.label("ESRB rating");
                            let selected = edit
                                .entry
                                .rating
                                .map(Rating::label)
                                .unwrap_or("None");
                            let response = egui::ComboBox::from_id_salt("collection-rating")
                                .width(300.0)
                                .selected_text(selected)
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_label(edit.entry.rating.is_none(), "None")
                                        .clicked()
                                    {
                                        edit.entry.rating = None;
                                    }
                                    for rating in Rating::ALL {
                                        if ui
                                            .selectable_label(
                                                edit.entry.rating == Some(rating),
                                                rating.label(),
                                            )
                                            .clicked()
                                        {
                                            edit.entry.rating = Some(rating);
                                        }
                                    }
                                });
                            focus_ring(ui, response.response.rect, edit.focus == 3, &self.ui_theme);
                            if response.response.clicked() {
                                edit.focus = 3;
                            }
                            if let Some(rating) = edit.entry.rating {
                                if let Some(texture) = self.collection_rating_texture(&ctx, rating) {
                                    let (_, rect) = ui.allocate_space(rating_badge_size(48.0));
                                    paint_texture_fit(ui, &texture, rect);
                                }
                            }
                        });
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("Screenshots")
                                    .strong()
                                    .color(self.ui_theme.text),
                            );
                            if self.collection_imports_pending > 0 {
                                ui.weak(format!(
                                    "Importing {} image(s)…",
                                    self.collection_imports_pending
                                ));
                            }
                            if edit.entry.screenshots.len() > COLLECTION_EDITOR_SCREENSHOT_STRIP {
                                if ui.small_button("›").clicked() {
                                    screenshot_delta = 1;
                                }
                                if ui.small_button("‹").clicked() {
                                    screenshot_delta = -1;
                                }
                            }
                            let focused = edit.focus == 7;
                            let response = ui.button("Add screenshots…");
                            focus_ring(ui, response.rect, focused, &self.ui_theme);
                            if response.clicked() {
                                edit.focus = 7;
                                action = Some(CollectionEditAction::AddScreenshots);
                            }
                        });
                        let screenshot_response = egui::Frame::NONE
                            .fill(self.ui_theme.surface2)
                            .corner_radius(egui::CornerRadius::same(6))
                            .inner_margin(4.0)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    if edit.entry.screenshots.is_empty() {
                                        ui.weak("Drop JPEG, PNG or WebP images here.");
                                    }
                                    for index in screenshot_window(
                                        edit.entry.screenshots.len(),
                                        edit.screenshot_selected,
                                        COLLECTION_EDITOR_SCREENSHOT_STRIP,
                                    ) {
                                        let Some(screenshot) =
                                            edit.entry.screenshots.get(index).cloned()
                                        else {
                                            continue;
                                        };
                                        let thumbnail = self
                                            .collection
                                            .screenshot_thumbnail(&edit.entry, &screenshot);
                                        let texture = thumbnail.as_ref().and_then(|path| {
                                            self.collection_texture(&ctx, path, [640, 360])
                                        });
                                        let (_, rect) =
                                            ui.allocate_space(egui::vec2(132.0, 76.0));
                                        let response = ui.interact(
                                            rect,
                                            ui.id().with(("edit-screenshot", index)),
                                            egui::Sense::click(),
                                        );
                                        ui.painter().rect_filled(
                                            rect,
                                            egui::CornerRadius::same(6),
                                            self.ui_theme.surface,
                                        );
                                        if let Some(texture) = texture {
                                            paint_texture_fit(ui, &texture, rect);
                                        } else if thumbnail.is_none() {
                                            ui.painter().text(
                                                rect.center(),
                                                egui::Align2::CENTER_CENTER,
                                                "Missing",
                                                egui::FontId::proportional(14.0),
                                                self.ui_theme.muted,
                                            );
                                        }
                                        let selected = index == edit.screenshot_selected;
                                        ui.painter().rect_stroke(
                                            rect,
                                            egui::CornerRadius::same(6),
                                            egui::Stroke::new(
                                                if selected { 3.0 } else { 1.0 },
                                                if selected {
                                                    self.ui_theme.accent
                                                } else {
                                                    self.ui_theme.border
                                                },
                                            ),
                                            egui::StrokeKind::Inside,
                                        );
                                        if response.clicked() {
                                            edit.screenshot_selected = index;
                                        }
                                        if ui.small_button("×").clicked() {
                                            remove_screenshot = Some(screenshot);
                                        }
                                    }
                                });
                            });
                        screenshot_drop_rect = Some(screenshot_response.response.rect);
                        if hovering_files
                            && hover_pos
                                .is_some_and(|position| screenshot_response.response.rect.contains(position))
                        {
                            ui.painter().rect_stroke(
                                screenshot_response.response.rect,
                                egui::CornerRadius::same(6),
                                egui::Stroke::new(3.0, self.ui_theme.accent),
                                egui::StrokeKind::Inside,
                            );
                        }
                        ui.separator();
                        ui.horizontal(|ui| {
                            let focused = edit.focus == 9;
                            let response = ui.button("Cancel");
                            focus_ring(ui, response.rect, focused, &self.ui_theme);
                            if response.clicked() {
                                edit.focus = 9;
                                action = Some(CollectionEditAction::Cancel);
                            }
                            let focused = edit.focus == 8;
                            let response = ui.button("Save");
                            focus_ring(ui, response.rect, focused, &self.ui_theme);
                            if response.clicked() {
                                edit.focus = 8;
                                action = Some(CollectionEditAction::Save);
                            }
                        });
                    });
                });
                controller_hint(
                    ui,
                    "D-pad: move  ·  Left/Right: rating/screenshots  ·  Cross: activate  ·  Circle: cancel",
                    &self.ui_theme,
                );
            });
        });

        if !dropped.is_empty() {
            let target = if screenshot_drop_rect
                .is_some_and(|rect| hover_pos.is_some_and(|position| rect.contains(position)))
            {
                CollectionDropTarget::Screenshots
            } else if box_drop_rect
                .is_some_and(|rect| hover_pos.is_some_and(|position| rect.contains(position)))
            {
                CollectionDropTarget::BoxArt
            } else {
                CollectionDropTarget::Automatic
            };
            self.apply_collection_drops(&edit, dropped, target);
        }
        self.collection_edit = Some(edit);
        if let Some(selected) = self
            .collection_edit
            .as_ref()
            .map(|edit| edit.screenshot_selected)
        {
            self.collection_screenshot_selected = selected;
        }
        if screenshot_delta != 0 {
            if let Some(edit) = self.collection_edit.as_mut() {
                if !edit.entry.screenshots.is_empty() {
                    edit.screenshot_selected = next_collection_index(
                        edit.entry.screenshots.len(),
                        edit.screenshot_selected,
                        screenshot_delta,
                    );
                    self.collection_screenshot_selected = edit.screenshot_selected;
                }
            }
            self.prune_collection_texture_cache();
        }
        if back {
            self.collection_edit = None;
            self.back_page();
            return;
        }
        if let Some(path) = remove_screenshot {
            let id = self
                .collection_edit
                .as_ref()
                .map(|edit| edit.entry.id.clone());
            let result = id
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("collection editor is not open"))
                .and_then(|id| self.collection.remove_screenshot(id, &path));
            if let Err(error) = result {
                self.push_toast(
                    format!("Could not remove screenshot: {error:#}"),
                    MessageKind::Error,
                    6.0,
                );
            } else {
                if let Some(id) = id {
                    self.invalidate_collection_imports(&id);
                }
                self.clear_collection_textures();
                self.refresh_collection_edit_assets_from_store();
            }
        }
        if let Some(action) = action {
            self.activate_collection_edit_action(action, &ctx);
            self.refresh_collection_edit_assets_from_store();
        }
    }

    fn refresh_collection_edit_assets_from_store(&mut self) {
        if let Some(edit) = self.collection_edit.as_mut() {
            if let Some(updated) = self.collection.entry(&edit.entry.id) {
                // Keep unsaved text/rating edits; only artwork is changed by
                // background imports and screenshot discovery.
                merge_collection_assets(&mut edit.entry, updated);
                edit.screenshot_selected = edit
                    .screenshot_selected
                    .min(edit.entry.screenshots.len().saturating_sub(1));
            }
        }
    }

    fn apply_collection_drops(
        &mut self,
        edit: &CollectionEditState,
        files: Vec<egui::DroppedFile>,
        target: CollectionDropTarget,
    ) {
        let paths: Vec<PathBuf> = files.into_iter().filter_map(|file| file.path).collect();
        if paths.is_empty() {
            self.push_toast(
                "Dropped files do not contain a readable path".into(),
                MessageKind::Warning,
                3.0,
            );
            return;
        }
        let mut queued = 0;
        for (index, path) in paths.into_iter().enumerate() {
            let kind = match target {
                CollectionDropTarget::Screenshots => CollectionImportKind::Screenshot,
                CollectionDropTarget::BoxArt if index == 0 => CollectionImportKind::BoxArt,
                CollectionDropTarget::BoxArt => continue,
                CollectionDropTarget::Automatic if index == 0 => CollectionImportKind::BoxArt,
                CollectionDropTarget::Automatic => CollectionImportKind::Screenshot,
            };
            self.queue_collection_import(edit.entry.id.clone(), kind, path);
            queued += 1;
        }
        if queued > 0 {
            self.push_toast(
                format!("Importing {queued} image(s)…"),
                MessageKind::Info,
                3.0,
            );
        }
    }

    fn browser_window(&mut self, ctx: &egui::Context) {
        let mut result = BrowseResult::None;
        let kind = self.file_browser.as_ref().map(|b| b.kind);
        let ui_theme = self.ui_theme;
        if let Some(browser) = self.file_browser.as_mut() {
            result = browser.show(ctx, &ui_theme);
        }
        if matches!(result, BrowseResult::None) {
            return;
        }
        self.file_browser = None;
        if let Some(kind) = kind {
            self.apply_browse_result(result, kind);
        }
    }

    fn apply_browse_result(&mut self, result: BrowseResult, kind: BrowseKind) {
        let BrowseResult::Chosen(path) = result else {
            return;
        };
        match kind {
            BrowseKind::Game => {
                self.config.last_game = path.to_string_lossy().to_string();
                let _ = self.config.save();
                // Put the launcher focus back on Play so the next Cross starts
                // the newly selected game.
                self.launcher_focus = 0;
            }
            BrowseKind::Bios => {
                let name = path
                    .file_name()
                    .map(|s| s.to_os_string())
                    .unwrap_or_else(|| "bios.bin".into());
                let dest = self.config.bios_dir.join(name);
                let same_file =
                    std::fs::canonicalize(&path).ok() == std::fs::canonicalize(&dest).ok();
                if same_file {
                    self.refresh_bios_files();
                    self.push_toast(
                        format!("BIOS already in {}", dest.display()),
                        MessageKind::Info,
                        4.0,
                    );
                    return;
                }
                match std::fs::copy(&path, &dest) {
                    Ok(_) => {
                        self.refresh_bios_files();
                        self.push_toast(
                            format!("Added BIOS {}", dest.display()),
                            MessageKind::Info,
                            4.0,
                        );
                    }
                    Err(e) => {
                        self.push_toast(
                            format!("Could not copy BIOS: {e}"),
                            MessageKind::Error,
                            6.0,
                        );
                    }
                }
            }
            BrowseKind::MemoryCard => {
                // The Memory Card Manager owns its own file browser.
            }
            BrowseKind::CollectionGame => {
                let id = self.collection.id_for_path(&path);
                match self.collection.add_game(&path) {
                    Ok(true) => {
                        self.select_collection_id(&id);
                        self.collection_screenshot_scan_requested = false;
                        self.request_collection_screenshot_scan();
                        self.push_toast("Added game to collection".into(), MessageKind::Info, 3.0);
                    }
                    Ok(false) => {
                        self.select_collection_id(&id);
                        self.push_toast(
                            "Game is already in the collection".into(),
                            MessageKind::Info,
                            3.0,
                        );
                    }
                    Err(error) => self.push_toast(
                        format!("Could not add game: {error:#}"),
                        MessageKind::Error,
                        6.0,
                    ),
                }
            }
            BrowseKind::Image => {
                let purpose = self.browse_purpose.take();
                match purpose {
                    Some(BrowsePurpose::CollectionBoxArt(id)) => {
                        self.queue_collection_import(id, CollectionImportKind::BoxArt, path);
                        self.push_toast("Importing box art…".into(), MessageKind::Info, 3.0);
                    }
                    Some(BrowsePurpose::CollectionScreenshot(id)) => {
                        self.queue_collection_import(id, CollectionImportKind::Screenshot, path);
                        self.push_toast("Importing screenshot…".into(), MessageKind::Info, 3.0);
                    }
                    _ => {}
                }
            }
        }
    }

    fn draw_toasts(&mut self, ctx: &egui::Context) {
        if self.toasts.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::new("toasts"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-16.0, 16.0))
            .show(ctx, |ui| {
                ui.set_max_width(560.0);
                for toast in &self.toasts {
                    let color = match toast.kind {
                        MessageKind::Info => self.ui_theme.info,
                        MessageKind::Warning => self.ui_theme.warning,
                        MessageKind::Error => self.ui_theme.error,
                        MessageKind::Debug => self.ui_theme.muted,
                    };
                    egui::Frame::NONE
                        .fill(color)
                        .inner_margin(egui::Margin::same(8))
                        .corner_radius(egui::CornerRadius::same(5))
                        .show(ui, |ui| {
                            let text_color = self.ui_theme.on_color(color);
                            ui.label(egui::RichText::new(&toast.text).color(text_color));
                        });
                    ui.add_space(4.0);
                }
            });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.process_worker_events();
        self.process_collection_events(&ctx);
        self.process_host_messages();
        self.poll_clipboard();
        self.poll_sdl(&ctx);
        self.update_measured_fps();
        let splash_finished = self.handle_splash(&ctx);
        if splash_finished {
            // Consume the key/click/controller press that dismissed the splash
            // instead of letting it activate a launcher row in the same frame.
            self.splash(ui);
            ctx.request_repaint_after(Duration::from_millis(16));
            return;
        }
        if !self.ui_input_locked(&ctx) {
            self.handle_frontend_keys(&ctx);
            self.handle_hotkeys(&ctx);
        }

        match self.screen {
            Screen::Splash => self.splash(ui),
            Screen::Launcher => self.launcher(ui),
            Screen::Game => self.game(ui),
            Screen::Settings => self.settings_page(ui),
            Screen::Controller => self.controller_page(ui),
            Screen::MemoryCard => self.memory_card_page(ui),
            Screen::Collection => self.collection_page(ui),
            Screen::CollectionEdit => self.collection_edit_page(ui),
            Screen::CollectionViewer => self.collection_viewer_page(ui),
        }

        self.browser_window(&ctx);
        if self.screen != Screen::Splash {
            self.draw_toasts(&ctx);
        }

        ctx.request_repaint_after(Duration::from_millis(16));
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.ui_theme.background.to_normalized_gamma_f32()
    }
}

fn fast_forward_enabled(latched: bool, tab_held: bool, overlay_open: bool, typing: bool) -> bool {
    !overlay_open && !typing && (latched || tab_held)
}

fn game_image_rect(view: egui::Rect, frame: [usize; 2], stretch: bool) -> egui::Rect {
    if stretch {
        return view;
    }
    let w = frame[0].max(1) as f32;
    let h = frame[1].max(1) as f32;
    let scale = (view.width() / w).min(view.height() / h).max(0.01);
    egui::Rect::from_center_size(view.center(), egui::vec2(w * scale, h * scale))
}

fn merge_collection_assets(draft: &mut GameEntry, stored: &GameEntry) {
    debug_assert_eq!(draft.id, stored.id);
    draft.box_art = stored.box_art.clone();
    draft.screenshots = stored.screenshots.clone();
}

fn collection_texture_key(path: &Path, max_size: [u32; 2]) -> String {
    format!("{}|{}x{}", path.to_string_lossy(), max_size[0], max_size[1])
}

fn cycle_rating(current: Option<Rating>, delta: i32) -> Option<Rating> {
    const VALUES: [Option<Rating>; 7] = [
        None,
        Some(Rating::Ec),
        Some(Rating::E),
        Some(Rating::E10Plus),
        Some(Rating::T),
        Some(Rating::M),
        Some(Rating::Ao),
    ];
    let index = VALUES
        .iter()
        .position(|value| *value == current)
        .unwrap_or(0) as i32;
    VALUES[(index + delta).rem_euclid(VALUES.len() as i32) as usize]
}

const RATING_BADGE_ASPECT: f32 = 203.0 / 285.0;

fn rating_badge_size(width: f32) -> egui::Vec2 {
    egui::vec2(width, width / RATING_BADGE_ASPECT)
}

fn paint_texture_fit(ui: &egui::Ui, texture: &egui::TextureHandle, rect: egui::Rect) {
    let [width, height] = texture.size();
    if width == 0 || height == 0 {
        return;
    }
    let scale = (rect.width() / width as f32)
        .min(rect.height() / height as f32)
        .max(0.01);
    let size = egui::vec2(width as f32 * scale, height as f32 * scale);
    let image_rect = egui::Rect::from_center_size(rect.center(), size);
    ui.painter().image(
        texture.id(),
        image_rect,
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        egui::Color32::WHITE,
    );
}

fn focus_ring(ui: &egui::Ui, rect: egui::Rect, focused: bool, theme: &UiTheme) {
    if !focused {
        return;
    }
    ui.painter().rect_stroke(
        rect.expand(2.0),
        egui::CornerRadius::same(7),
        egui::Stroke::new(2.0, theme.accent),
        egui::StrokeKind::Outside,
    );
}

/// Sliders need their own rail/handle colours: the regular inactive widget
/// fill matches the window background in several themes, which hides the
/// track entirely. Keep the accent trailing fill so the current value stays
/// readable in both dark and light themes.
fn shader_slider(
    ui: &mut egui::Ui,
    theme: &UiTheme,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    text: &str,
) -> egui::Response {
    ui.scope(|ui| {
        let visuals = ui.visuals_mut();
        visuals.slider_trailing_fill = true;
        visuals.widgets.inactive.bg_fill = theme.focus_fill;
        visuals.widgets.inactive.weak_bg_fill = theme.focus_fill;
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.5, theme.accent);
        ui.add(egui::Slider::new(value, range).text(text))
    })
    .inner
}

fn settings_category_label<'a>(key: &'a str, fallback: &'a str) -> &'a str {
    match key {
        "console" => "Console",
        "enhancement" => "Graphics",
        "display" => "Display",
        "port" => "Ports",
        "advanced" => "Advanced",
        _ if fallback.is_empty() => key,
        _ => fallback,
    }
}

fn choose_port_device(types: &[(String, u32)], configured: Option<u32>) -> Option<u32> {
    let valid = |id: u32| types.iter().any(|(_, i)| *i == id);
    configured
        .filter(|id| valid(*id))
        .or_else(|| {
            types
                .iter()
                .find(|(name, _)| name.contains("DualShock") || name.contains("Analog"))
                .map(|(_, id)| *id)
        })
        .or_else(|| types.first().map(|(_, id)| *id))
}

fn player_display_name(sdl: &SdlState, player: usize) -> String {
    sdl.player_name(player)
        .map(str::to_string)
        .unwrap_or_else(|| {
            if sdl.player_guid(player).is_empty() {
                "None".to_string()
            } else {
                "Disconnected".to_string()
            }
        })
}

fn controller_label(controllers: &[ControllerEntry], entry: &ControllerEntry) -> String {
    let duplicates = controllers
        .iter()
        .filter(|controller| controller.guid == entry.guid)
        .count();
    if duplicates > 1 {
        format!("{} [{}]", entry.name, entry.instance_id)
    } else {
        entry.name.clone()
    }
}

fn consume_escape(ctx: &egui::Context) {
    ctx.input_mut(|input| {
        input.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
    });
}

fn key_to_nav(ctx: &egui::Context) -> Option<NavAction> {
    if ctx.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
        Some(NavAction::Up)
    } else if ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
        Some(NavAction::Down)
    } else if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft)) {
        Some(NavAction::Left)
    } else if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
        Some(NavAction::Right)
    } else if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
        Some(NavAction::Confirm)
    } else if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        Some(NavAction::Cancel)
    } else if ctx.input(|i| i.key_pressed(egui::Key::Y)) {
        Some(NavAction::Edit)
    } else if ctx.input(|i| i.key_pressed(egui::Key::PageUp)) {
        Some(NavAction::PrevTab)
    } else if ctx.input(|i| i.key_pressed(egui::Key::PageDown)) {
        Some(NavAction::NextTab)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types() -> Vec<(String, u32)> {
        vec![
            ("Digital Controller".to_string(), 1),
            ("DualShock Controller".to_string(), 258),
            ("Analog Controller".to_string(), 261),
        ]
    }

    #[test]
    fn launcher_places_collection_after_browse_without_recent_rows() {
        let items = LauncherItem::launcher_items();
        assert_eq!(
            &items[..4],
            [
                LauncherItem::Play,
                LauncherItem::BootBios,
                LauncherItem::BrowseGame,
                LauncherItem::GameCollection,
            ]
        );
        assert_eq!(items.len(), 18);
        assert_eq!(
            items
                .iter()
                .filter(|item| **item == LauncherItem::GameCollection)
                .count(),
            1
        );
    }

    #[test]
    fn configured_port_device_wins_when_valid() {
        assert_eq!(choose_port_device(&types(), Some(1)), Some(1));
    }

    #[test]
    fn invalid_port_device_falls_back_to_analog() {
        assert_eq!(choose_port_device(&types(), Some(999)), Some(258));
    }

    #[test]
    fn port_device_falls_back_to_first_type() {
        let digital_only = vec![("Digital Controller".to_string(), 1)];
        assert_eq!(choose_port_device(&digital_only, None), Some(1));
    }

    #[test]
    fn empty_port_types_have_no_device() {
        assert_eq!(choose_port_device(&[], Some(258)), None);
    }

    #[test]
    fn fps_meter_waits_for_first_sample() {
        let mut meter = FpsMeter::default();
        assert_eq!(meter.display(), "-- FPS");
        meter.update(0, Instant::now());
        assert_eq!(meter.display(), "-- FPS");
    }

    #[test]
    fn fps_meter_reports_measured_rate() {
        let base = Instant::now();
        let mut meter = FpsMeter::default();
        meter.update(0, base);
        meter.update(30, base + Duration::from_millis(500));
        assert!((meter.value() - 60.0).abs() < 0.01);
        assert_eq!(meter.display(), "60.0 FPS");
    }

    #[test]
    fn fps_meter_suspend_keeps_last_value() {
        let base = Instant::now();
        let mut meter = FpsMeter::default();
        meter.update(0, base);
        meter.update(30, base + Duration::from_millis(500));
        let before = meter.display();
        meter.suspend();
        assert_eq!(meter.display(), before);
    }

    #[test]
    fn fps_meter_zero_frames_reports_zero() {
        let base = Instant::now();
        let mut meter = FpsMeter::default();
        meter.update(100, base);
        meter.update(100, base + Duration::from_millis(500));
        assert_eq!(meter.display(), "0.0 FPS");
    }

    #[test]
    fn duplicate_guid_controllers_show_instance_ids() {
        let controllers = vec![
            ControllerEntry {
                index: 0,
                instance_id: 10,
                name: "DualShock 4".to_string(),
                guid: "same".to_string(),
            },
            ControllerEntry {
                index: 1,
                instance_id: 11,
                name: "DualShock 4".to_string(),
                guid: "same".to_string(),
            },
        ];
        assert!(controller_label(&controllers, &controllers[0]).contains("[10]"));
        assert!(controller_label(&controllers, &controllers[1]).contains("[11]"));
    }

    #[test]
    fn settings_categories_use_short_labels() {
        assert_eq!(
            settings_category_label("console", "Console Settings"),
            "Console"
        );
        assert_eq!(
            settings_category_label("enhancement", "Enhancement Settings"),
            "Graphics"
        );
        assert_eq!(
            settings_category_label("display", "Display Settings"),
            "Display"
        );
        assert_eq!(settings_category_label("port", "Port Settings"), "Ports");
        assert_eq!(
            settings_category_label("advanced", "Advanced Settings"),
            "Advanced"
        );
        assert_eq!(
            settings_category_label("custom", "Custom Category"),
            "Custom Category"
        );
    }

    #[test]
    fn game_image_rect_fits_or_stretches() {
        let view = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(1000.0, 1000.0));
        let fit = game_image_rect(view, [320, 240], false);
        assert_eq!(fit.width(), 1000.0);
        assert_eq!(fit.height(), 750.0);
        assert_eq!(fit.center(), view.center());

        let stretch = game_image_rect(view, [320, 240], true);
        assert_eq!(stretch, view);
    }

    #[test]
    fn rating_badges_keep_the_requested_aspect_ratio() {
        let size = rating_badge_size(48.0);
        assert!((size.x / size.y - 203.0 / 285.0).abs() < 0.0001);
    }

    #[test]
    fn collection_showcase_navigation_wraps_without_pages() {
        assert_eq!(next_collection_index(0, 0, 1), 0);
        assert_eq!(next_collection_index(1, 0, -1), 0);
        assert_eq!(next_collection_index(9, 0, -1), 8);
        assert_eq!(next_collection_index(9, 8, 1), 0);
        assert_eq!(next_collection_index(9, 4, COLLECTION_JUMP), 0);
    }

    #[test]
    fn collection_actions_match_the_showcase_panel() {
        assert_eq!(
            COLLECTION_ACTIONS,
            [
                CollectionAction::Launch,
                CollectionAction::Screenshots,
                CollectionAction::Edit,
            ]
        );
    }

    #[test]
    fn collection_rating_cycles_through_all_badges_and_none() {
        let mut rating = cycle_rating(None, 1);
        for expected in Rating::ALL {
            assert_eq!(rating, Some(expected));
            rating = cycle_rating(rating, 1);
        }
        assert_eq!(rating, None);
        assert_eq!(cycle_rating(None, -1), Some(Rating::Ao));
    }

    #[test]
    fn collection_art_refresh_preserves_unsaved_metadata() {
        let mut draft = GameEntry::new(Path::new("/games/Game.cue"));
        draft.title = "Unsaved title".into();
        draft.release_date = "2001-02-03".into();
        draft.description = "Unsaved description".into();
        draft.rating = Some(Rating::M);
        let mut stored = draft.clone();
        stored.title = "Saved title".into();
        stored.box_art = Some(PathBuf::from("/collection/boxart.png"));
        stored.screenshots = vec![PathBuf::from("/collection/screenshot.png")];
        merge_collection_assets(&mut draft, &stored);
        assert_eq!(draft.title, "Unsaved title");
        assert_eq!(draft.release_date, "2001-02-03");
        assert_eq!(draft.description, "Unsaved description");
        assert_eq!(draft.rating, Some(Rating::M));
        assert_eq!(draft.box_art, stored.box_art);
        assert_eq!(draft.screenshots, stored.screenshots);
    }

    #[test]
    fn fast_forward_combines_latch_tab_and_menu_state() {
        assert!(!fast_forward_enabled(false, false, false, false));
        assert!(fast_forward_enabled(true, false, false, false));
        assert!(fast_forward_enabled(false, true, false, false));
        assert!(!fast_forward_enabled(true, true, true, false));
        assert!(!fast_forward_enabled(true, true, false, true));
    }
}
