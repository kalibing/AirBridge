#![windows_subsystem = "windows"]
mod i18n;
mod gpu_video;
mod icon;
mod logging;
mod media;
mod platform;
#[allow(dead_code)] // Retained media/codec tests; recording is not exposed by the app.
mod recording;
mod settings;
mod supervisor;
mod theme_transition;
mod ui;
mod ui_style;
mod video_display;
use std::{
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub static RECEIVER_FAILED: AtomicBool = AtomicBool::new(false);
pub fn root() -> io::Result<PathBuf> {
    if let Some(root) = std::env::var_os("AIRBRIDGE_ROOT") {
        return Ok(root.into());
    }
    let exe = std::env::current_exe()?;
    let parent = exe
        .parent()
        .ok_or_else(|| io::Error::other("Executable has no directory"))?;
    let development_binary = parent
        .file_name()
        .is_some_and(|n| n == "debug" || n == "release")
        && parent
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "target");
    if !development_binary {
        return Ok(parent.into());
    }
    let checkout = parent
        .ancestors()
        .nth(4)
        .filter(|root| root.join("source/rust/Cargo.toml").is_file());
    Ok(checkout.unwrap_or(parent).into())
}
fn option(name: &str) -> Option<String> {
    let args = std::env::args().collect::<Vec<_>>();
    args.windows(2).find(|p| p[0] == name).map(|p| p[1].clone())
}
/// Set by the UI to restart the AirPlay service in place with freshly saved
/// settings; the receiver window stays open instead of the process restarting.
pub static SERVICE_RESTART: AtomicBool = AtomicBool::new(false);
pub fn restart_service() {
    SERVICE_RESTART.store(true, Ordering::Release);
}
fn settings_path() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let appdata = std::env::var_os("APPDATA").ok_or("APPDATA is missing")?;
    Ok(PathBuf::from(appdata).join("AirPlay-Windows/settings.ini"))
}
fn service_config(
    settings: &settings::Settings,
    seed: [u8; 32],
    model: &Arc<Mutex<media::Model>>,
    headless: bool,
) -> Result<rust_airplay::Config, Box<dyn std::error::Error>> {
    let playback: Arc<dyn rust_airplay::Renderer> = if headless {
        Arc::new(rust_airplay::NullRenderer::new())
    } else {
        let mut p = media::Playback::new(model.clone());
        p.hardware = settings.flag("mirror_hwaccel", true);
        Arc::new(p)
    };
    let mut config = rust_airplay::Config::new(settings.name(), seed, playback);
    config.port = option("--port")
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(7000);
    config.advertise = !std::env::args().any(|a| a == "--no-mdns");
    if std::env::args().any(|a| a == "--loopback") {
        config.bind = "127.0.0.1".parse()?;
    }
    config.pin = rust_airplay::server::PinMode::Disabled;
    // A phone uses several concurrent control/event connections. Replacing its
    // connection at accept time would disconnect pairing and mirror setup.
    config.nohold = false;
    config.features = Some(
        (rust_airplay::server::DEFAULT_FEATURES & !((1 << 4) | (1 << 5)))
            | if settings.flag("hevc_enabled", true) {
                1 << 42
            } else {
                0
            },
    );
    let (width, height) = settings.resolution();
    config.display.width = width.into();
    config.display.height = height.into();
    config.display.max_fps = settings.number("max_fps", 60, 1, 120).into();
    config.display.refresh_rate = settings.number("refresh_rate", 60, 24, 240) as f64;
    config.on_metadata = Some(Arc::new({
        let model = model.clone();
        move |bytes| {
            let text = rust_airplay::media::dmap::text(bytes);
            media::lock(&model).metadata = text;
        }
    }));
    config.on_artwork = Some(Arc::new({
        let model = model.clone();
        move |mime, bytes| match media::artwork(mime, bytes) {
            Ok(p) => media::lock(&model).artwork = Some(Arc::new(p)),
            Err(e) => log::warn!("artwork rejected: {e}"),
        }
    }));
    Ok(config)
}
/// Native long side in pixels of an Apple device model identifier, when known.
fn native_side(model: &str) -> Option<u32> {
    let side = match model {
        // iPad Pro 13-inch (M4)
        "iPad16,5" | "iPad16,6" => 2752,
        // iPad Pro 11-inch (M4)
        "iPad16,3" | "iPad16,4" => 2420,
        // iPad Pro 12.9-inch, all generations; iPad Air 13-inch (M2)
        "iPad6,7" | "iPad6,8" | "iPad7,1" | "iPad7,2" | "iPad8,5" | "iPad8,6" | "iPad8,7"
        | "iPad8,8" | "iPad8,11" | "iPad8,12" | "iPad13,8" | "iPad13,9" | "iPad13,10"
        | "iPad13,11" | "iPad14,5" | "iPad14,6" | "iPad14,10" | "iPad14,11" => 2732,
        // iPad Pro 11-inch (1st-4th generation)
        "iPad8,1" | "iPad8,2" | "iPad8,3" | "iPad8,4" | "iPad8,9" | "iPad8,10" | "iPad13,4"
        | "iPad13,5" | "iPad13,6" | "iPad13,7" | "iPad14,3" | "iPad14,4" => 2388,
        // iPad Air (4th/5th, 11-inch M2) and iPad (10th generation)
        "iPad13,1" | "iPad13,2" | "iPad13,16" | "iPad13,17" | "iPad14,8" | "iPad14,9"
        | "iPad13,18" | "iPad13,19" => 2360,
        // iPad mini (6th generation)
        "iPad14,1" | "iPad14,2" => 2266,
        m if m.starts_with("iPad") => 2160,
        m if m.starts_with("iPhone") => 2796,
        _ => return None,
    };
    Some(side)
}
fn receiver(root: PathBuf) -> Result<i32, Box<dyn std::error::Error>> {
    ffmpeg_next::init()?;
    // Adapt automatic resolution to the connecting device: the display size is
    // advertised before a device identifies itself, so remember its native size
    // and advertise that from the next connection on.
    let _ = rust_airplay::server::SETUP_HOOK.set(Box::new(|client| {
        log::info!("client connected model={} name={}", client.model, client.name);
        if let Some(side) = native_side(&client.model) {
            ui::remember_device_side(side);
        }
    }));
    let mut settings = settings::Settings::load(settings_path()?)?;
    i18n::initialize(&mut settings);
    let data = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or("LOCALAPPDATA is missing")?
        .join("AirBridge");
    let seed = settings::identity(&data.join("rust-identity.key"))?;
    let headless = std::env::args().any(|a| a == "--headless");
    let model = Arc::new(Mutex::new(media::Model {
        status: "Ready — select AirBridge in Screen Mirroring".into(),
        smooth_scaling: settings.flag("mirror_smooth_scaling", false),
        unfiltered_scaling: settings.flag("mirror_unfiltered_scaling", false),
        show_stats: settings.flag("show_stats", false),
        ..Default::default()
    }));
    let mut config = service_config(&settings, seed, &model, headless)?;
    let preview_stop = Arc::new(AtomicBool::new(false));
    let preview = if let Some(path) = option("--preview-fixture") {
        config.advertise = false;
        config.bind = "127.0.0.1".parse()?;
        config.port = 0;
        let renderer = config.renderer.clone();
        let stop = preview_stop.clone();
        Some(std::thread::spawn(move || {
            let result = (|| -> Result<(), Box<dyn std::error::Error>> {
                let mut input = ffmpeg_next::format::input(&path)?;
                let codec = match input
                    .streams()
                    .best(ffmpeg_next::media::Type::Video)
                    .ok_or("No video stream")?
                    .parameters()
                    .id()
                {
                    ffmpeg_next::codec::Id::H264 => rust_airplay::VideoCodec::H264,
                    ffmpeg_next::codec::Id::HEVC => rust_airplay::VideoCodec::H265,
                    _ => return Err("Preview expects Annex-B H.264/HEVC fixture".into()),
                };
                let stream = renderer.open_video(rust_airplay::VideoConfig {
                    width: None,
                    height: None,
                    codec,
                })?;
                for (_, packet) in input.packets() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    stream.push(rust_airplay::VideoFrame {
                        data: packet.data().ok_or("Empty packet")?.to_vec(),
                        timestamp: 0,
                        keyframe: packet.is_key(),
                    })?;
                    std::thread::sleep(Duration::from_millis(33));
                }
                while !stop.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                stream.close()?;
                Ok(())
            })();
            if let Err(e) = result {
                log::error!("fixture preview failed: {e}");
                RECEIVER_FAILED.store(true, Ordering::Release);
            }
        }))
    } else {
        None
    };
    let duration = option("--duration-seconds")
        .map(|s| s.parse::<u64>())
        .transpose()?;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    log::info!(
        "Rust receiver starting name={} port={} mdns={} root={}",
        config.name,
        config.port,
        config.advertise,
        root.display()
    );
    let service_model = model.clone();
    let work = move || -> Result<(), String> {
        // serve() needs a 'static shutdown future, so the stop signal and the
        // optional run limit are folded into one flag that each run polls.
        let quit = Arc::new(AtomicBool::new(false));
        std::thread::spawn({
            let quit = quit.clone();
            move || {
                let _ = stopped.blocking_recv();
                quit.store(true, Ordering::Release);
            }
        });
        let deadline = duration.map(|seconds| std::time::Instant::now() + Duration::from_secs(seconds));
        loop {
            // A fresh runtime per run: shutting it down ends every connection and
            // stream task of the previous run, so the device cannot keep talking
            // to a stale session after an in-place restart.
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(3)
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            let shutdown = {
                let quit = quit.clone();
                async move {
                    loop {
                        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                            quit.store(true, Ordering::Release);
                        }
                        if quit.load(Ordering::Acquire)
                            || SERVICE_RESTART.swap(false, Ordering::AcqRel)
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            };
            let result = runtime
                .block_on(rust_airplay::serve(config, shutdown))
                .map_err(|e| e.to_string());
            if let Err(e) = &result {
                log::error!("receiver failed: {e}");
                RECEIVER_FAILED.store(true, Ordering::Release);
            }
            runtime.shutdown_timeout(Duration::from_secs(2));
            if result.is_err() || quit.load(Ordering::Acquire) {
                return result;
            }
            // Restart in place: retire the old session's picture and display
            // worker (they check the generation), then serve the saved settings.
            log::info!("restarting AirPlay service with updated settings");
            {
                let mut m = media::lock(&service_model);
                m.generation += 1;
                m.picture = None;
                m.frames = 0;
                m.decoded_frames = 0;
            }
            std::thread::sleep(Duration::from_millis(300));
            config = settings_path()
                .map_err(|e| e.to_string())
                .and_then(|path| settings::Settings::load(path).map_err(|e| e.to_string()))
                .and_then(|s| {
                    service_config(&s, seed, &service_model, headless).map_err(|e| e.to_string())
                })
                .inspect_err(|e| {
                    log::error!("cannot rebuild receiver configuration: {e}");
                    RECEIVER_FAILED.store(true, Ordering::Release);
                })?;
        }
    };
    if headless {
        work().map_err(io::Error::other)?;
        return Ok(0);
    }
    let worker = std::thread::spawn(work);
    let result = ui::receiver(model, settings);
    preview_stop.store(true, Ordering::Release);
    if let Some(preview) = preview {
        let _ = preview.join();
    }
    let _ = stop.send(());
    let service_result = worker
        .join()
        .map_err(|_| io::Error::other("Receiver thread panicked"))?;
    service_result.map_err(io::Error::other)?;
    Ok(result?)
}
fn run() -> Result<i32, Box<dyn std::error::Error>> {
    let root = root()?;
    let is_receiver = std::env::args().any(|a| a == "--receiver");
    logging::FileLogger::install(root.join("logs").join(if is_receiver {
        "rust-receiver.log"
    } else {
        "rust-supervisor.log"
    }))?;
    std::panic::set_hook(Box::new(|p| {
        log::error!("panic: {p}");
        RECEIVER_FAILED.store(true, Ordering::Release);
    }));
    if is_receiver {
        return receiver(root);
    }
    let Some(_instance) = platform::Instance::acquire()? else {
        platform::focus();
        return Ok(0);
    };
    ui::shell(root)?;
    Ok(0)
}
fn main() {
    let code = match run() {
        Ok(code) => code,
        Err(e) => {
            log::error!("fatal: {e}");
            if !std::env::args().any(|a| a == "--headless" || a == "--receiver") {
                platform::error(&e.to_string());
            }
            1
        }
    };
    std::process::exit(code);
}
