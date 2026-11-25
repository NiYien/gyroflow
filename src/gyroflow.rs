// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2021-2022 Adrian <adrian.eddy at gmail>

#![recursion_limit = "4096"]
#![windows_subsystem = "windows"]

use cpp::*;
use qmetaobject::*;
use qml_video_rs::video_item::MDKVideoItem;
use std::cell::RefCell;

pub use gyroflow_core as core;
mod crm;
mod xocn;
mod xocn_gpu;
mod mobile_content;
mod cli;
pub mod controller;
pub mod distribution;
pub mod external_sdk;
pub mod network;
pub mod niyien_device;
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub mod nle_plugins;
pub mod rendering;
mod resources;
#[cfg(not(compiled_qml))]
mod resources_qml;
pub mod util;
pub use gyroflow_core::log_context;
pub mod logger;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod crash;
pub mod feedback;
pub mod ui {
    pub mod ui_tools;
    pub mod components {
        pub mod FrequencyGraph;
        pub mod Settings;
        pub mod settings_policy;
        pub mod TimelineGyroChart;
        pub mod TimelineKeyframesView;
    }
}
pub mod qt_gpu {
    pub mod qrhi_undistort;
}

use ui::components::FrequencyGraph::FrequencyGraph;
use ui::components::Settings::Settings;
use ui::components::TimelineGyroChart::TimelineGyroChart;
use ui::components::TimelineKeyframesView::TimelineKeyframesView;
use ui::ui_tools::{UITools, theme_name_from_index};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

cpp! {{
    #include <QQuickStyle>
    #include <QQuickWindow>
    #include <QQmlContext>
    #include <QLoggingCategory>
    #include <QtGui/QGuiApplication>
    #include <QIcon>

    #include "src/ui_live_reload.cpp"

    #ifdef Q_OS_ANDROID
    #   include <QtCore/private/qandroidextras_p.h>
    #   include <QtCore/qcoreapplication_platform.h>
    #endif
}}

fn entry() {
    let startup_started = std::time::Instant::now();
    let mobile_startup = cfg!(any(target_os = "android", target_os = "ios"))
        || std::env::var("GYROFLOW_MOBILE_UI_TEST").as_deref() == Ok("1");
    // 本地 QML 开发调试时临时改为 true 可开启热重载（引擎从 CARGO_MANIFEST_DIR 读 QML 源文件）。
    // Release / CI build 必须为 false，否则 QML 路径会硬编码为构建机磁盘路径，
    // 导致用户运行时 UI 加载失败（见 gyroflow.log: "QQmlApplicationEngine failed to load component"）。
    let ui_live_reload = false;

    #[cfg(target_os = "windows")]
    unsafe {
        use windows::Win32::System::Console::*;
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() && cli::will_run_in_console() {
            let _ = AllocConsole();
        }
    }

    let _ = util::install_crash_handler();
    util::init_logging();
    // Wipe Qt RHI / QML caches when CARGO_PKG_VERSION changes; stale caches across
    // builds can corrupt heap and crash V4 in unrelated places. See util.rs for details.
    util::invalidate_qt_cache_if_version_changed();
    util::update_rlimit();
    util::set_android_context();
    #[cfg(any(target_os = "ios", target_os = "android"))]
    for key in ["telemetryAnonId", "telemetryAnonIdCreatedAt", "telemetryIdentityOrigin"] {
        gyroflow_core::settings::remove(key);
    }
    // Keep the base hook independent of Rust thread metadata. Qt and MDK can
    // panic while destroying a foreign render thread after Rust TLS is gone.
    std::panic::set_hook(Box::new(|info| {
        ::log::error!(target: "panic", "{info}")
    }));

    // Rust-panic crash dump (Phase 1 of feedback system). Installed after the
    // thread-agnostic base hook so normal panics are packaged first and then
    // logged. Late TLS-teardown panics bypass the contextual dump safely.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        crash::register_panic_hook();
        crash::maybe_trigger_test_panic();
    }

    // Phase 4: retry any pending feedback uploads from a prior session in
    // the background. Idempotent — failed retries leave files in place.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        std::thread::Builder::new().name("feedback-retry-pending".into()).spawn(|| {
            feedback::uploader::retry_pending();
        }).ok();
    }

    // Enable cubecl SPIR-V pipeline cache before any wgpu device probe so the
    // cubecl GlobalConfig can still accept `set()`. Without this, NeuFlow Burn
    // warmup recompiles every kernel on every launch (~4-5 s).
    #[cfg(neuflow_burn_enabled)]
    core::neuflow_burn::init_cubecl_cache();

    let brand = gyroflow_core::distribution::config().brand.clone();
    #[cfg(target_os = "ios")]
    let brand = {
        let mut brand = brand;
        brand.display_name = env!("NIYIEN_IOS_DISPLAY_NAME").to_owned();
        brand.application_name = "NiYien".to_owned();
        brand
    };
    #[cfg(target_os = "android")]
    let brand = {
        let mut brand = brand;
        brand.display_name = env!("NIYIEN_ANDROID_DISPLAY_NAME").to_owned();
        brand.application_name = "NiYien".to_owned();
        brand
    };
    let organization_name = QString::from(brand.organization_name.as_str());
    let organization_domain = QString::from(brand.organization_domain.as_str());
    let application_name = QString::from(brand.application_name.as_str());
    cpp!(unsafe [organization_name as "QString", organization_domain as "QString", application_name as "QString"] {
        qApp->setOrganizationName(organization_name);
        qApp->setOrganizationDomain(organization_domain);
        qApp->setApplicationName(application_name);

        QMessageLogger("", 0, "main").debug(QLoggingCategory("gyroflow")) << "Qt version:" << qVersion();
    });
    ::log::debug!("{} {}", brand.display_name, util::get_version());

    let mut open_file = String::new();
    let mut open_preset = String::new();
    if cli::run(&mut open_file, &mut open_preset) {
        return;
    }

    // Past the CLI hand-off, so a headless render still applies a project's
    // stabilization settings verbatim. From here on this is the GUI, where a
    // stored setting the user can neither see nor reach must not drive the
    // output — see ui::components::settings_policy.
    ui::components::settings_policy::init();

    if cfg!(compiled_qml) {
        // For some reason on some devices QML detects that debugger is connected and fails to load pre-compiled qml files
        cpp!(unsafe [] { qputenv("QML_FORCE_DISK_CACHE", "1"); });
    }

    crate::resources::rsrc();
    #[cfg(not(compiled_qml))]
    crate::resources_qml::rsrc_qml();

    qml_video_rs::register_qml_types();
    qml_register_type::<TimelineGyroChart>(
        cstr::cstr!("Gyroflow"),
        1,
        0,
        cstr::cstr!("TimelineGyroChart"),
    );
    qml_register_type::<TimelineKeyframesView>(
        cstr::cstr!("Gyroflow"),
        1,
        0,
        cstr::cstr!("TimelineKeyframesView"),
    );
    qml_register_type::<FrequencyGraph>(
        cstr::cstr!("Gyroflow"),
        1,
        0,
        cstr::cstr!("FrequencyGraph"),
    );

    let icons_path = if ui_live_reload {
        QString::from(format!("{}/resources/icons/", env!("CARGO_MANIFEST_DIR")))
    } else {
        QString::from(":/resources/icons/")
    };
    cpp!(unsafe [icons_path as "QString"] {
        qputenv("QT_QUICK_FLICKABLE_WHEEL_DECELERATION", "5000");
        QQuickStyle::setStyle("Material");
        QIcon::setThemeName(QStringLiteral("Gyroflow"));
        QIcon::setThemeSearchPaths(QStringList() << icons_path);

        #ifdef Q_OS_ANDROID
            // QQuickWindow::setGraphicsApi(QSGRendererInterface::Vulkan);
            int av_jni_set_java_vm(void *vm, void *log_ctx);
            av_jni_set_java_vm(QJniEnvironment::javaVM(), nullptr);

            // FFmpeg 7.0
            // int av_jni_set_android_app_ctx(void *app_ctx, void *log_ctx);
            // av_jni_set_android_app_ctx(QNativeInterface::QAndroidApplication::context(), nullptr);
        #endif

        // QQuickWindow::setGraphicsApi(QSGRendererInterface::OpenGL);
        // QQuickWindow::setGraphicsApi(QSGRendererInterface::Vulkan);
        // QQuickWindow::setGraphicsApi(QSGRendererInterface::Direct3D12);
    });

    #[cfg(any(target_os = "android", target_os = "ios"))]
    if !gyroflow_core::settings::contains("defaultCodec") {
        gyroflow_core::settings::set("defaultCodec", 0.into()); // default to H.264 on mobile
    }

    util::save_exe_location();
    let sdk_path = external_sdk::SDK_PATH
        .as_ref()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_default();
    ::log::debug!(
        "Executable path: {:?}",
        gyroflow_core::settings::try_get("exeLocation")
    );
    ::log::debug!("SDK path: {:?}", sdk_path);

    //crate::core::util::rename_calib_videos();

    if cfg!(target_os = "windows") {
        MDKVideoItem::setGlobalOption(
            "MDK_KEY",
            "B8CEBC8918208CC54EA34140E52A5623A6BE93647EE76DAC5A1E1FBD663E04164E6820E1B19A8AF79688FD500FF66F847EED46019B1EFC9F4BBD6C6BADD20D01A0CE4376E7DF733AB15CBEBF1AD5A9DCA4BE8423079502CA3671689528575D7F2B0609CEFFF3D39EF3E65A9184855B7228B10EFEA64F5F660980AC30BEAA0D01",
        );
        MDKVideoItem::setGlobalOption("plugins", "mdk-braw:mdk-r3d");
    } else if cfg!(any(target_os = "macos", target_os = "ios", target_os = "android")) {
        MDKVideoItem::setGlobalOption(
            "MDK_KEY",
            if cfg!(any(target_os = "ios", target_os = "android")) {
                "F7FC8E66010FD845F3655E7E95216F9CFCF16D50A7F80DEDDDDFE378E9EB14162A775F9A60E2B53C34E625919CF2F4328A037280364CBF7B5885BAC83C3CB80A08037199FEF027BA0C9AA1816ADE9063FCF17833C8952383B4A68A1D87C567624B1536F60998D04EB941CB9F3FD3CE6405830482BA614D4AAADE36DA5D4A5036"
            } else {
                "F07FEBAD7FDC40912CF4D2E9EC3017DB2325510465327A10564C1B7BC5B7BCD3BD4065FE91DC3A1A659CEBDDF1DCB15A836053B4550BEF821077769B1D54960DD77B14528023BF6ED30B2D1613CFE824212542670A5F547E3F35721EAB99DBAACF2F0392FEAB0369F6EF9D0380897C1A4746CED22F15E35FF6023BE0A753960D"
            },
        );
        if cfg!(target_os = "ios") {
            MDKVideoItem::setGlobalOption("plugins", "mdk-braw");
        } else if cfg!(target_os = "macos") {
            MDKVideoItem::setGlobalOption("plugins", "mdk-braw:mdk-r3d");
        }
    } else if cfg!(target_os = "linux") {
        MDKVideoItem::setGlobalOption(
            "MDK_KEY",
            "0EABF49B78DB52431F40AF38DCDD9F5254E0D7ACAC4F865FAD308EF6ACE3709AFF1484DB85D3338FF05D597AB61C3E751CFABA5EC9B015986C967678FAF650084EAB0B648724ADBCE0BF50C7232260AD56E0D8CBD53DE939C15FF9DBC28A09F39A7A2D5612A0BB02253F3074892E7A5CD7B38F0BCB89C5BF44DEC495B7B25008",
        );
        MDKVideoItem::setGlobalOption("plugins", "mdk-braw:mdk-r3d");
    }

    if cfg!(target_os = "linux") {
        // Init wgpu before Qt because of a bug in `khronos-egl`
        gyroflow_core::gpu::wgpu::WgpuWrapper::list_devices();
    }

    let _ = external_sdk::cleanup();

    let ctl = RefCell::new(controller::Controller::new());
    if !ui::components::settings_policy::gate_disabled() {
        // The core reads persisted settings before the QML settings gate applies.
        // Start each Simple-mode session with hardware decoding enabled, without
        // overwriting Full-mode preferences or changing per-codec fallback.
        ctl.borrow().stabilizer.set_gpu_decoding(true);
        ::log::info!(target: "video.codec", "GPU decoding enabled for Simple-mode startup");
    }
    let ctlpinned = unsafe { QObjectPinned::new(&ctl) };

    let ui_tools = RefCell::new(UITools::default());
    let ui_tools_pinned = unsafe { QObjectPinned::new(&ui_tools) };

    let settings = RefCell::new(Settings::default());
    let settings_pinned = unsafe { QObjectPinned::new(&settings) };

    let rq = RefCell::new(rendering::render_queue::RenderQueue::new(
        ctl.borrow().stabilizer.clone(),
    ));
    let rqpinned = unsafe { QObjectPinned::new(&rq) };

    let fs = RefCell::new(controller::Filesystem::default());
    let fspinned = unsafe { QObjectPinned::new(&fs) };

    util::set_url_catcher(fspinned.get_or_create_cpp_object());
    util::cleanup_ios_video_imports();
    util::register_url_handlers();

    let mut engine = QmlEngine::new();
    util::catch_qt_file_open(|url| {
        engine.set_property("openFileOnStart".into(), url.into());
    });
    let screen_size_inch = cpp!(unsafe[] -> f64 as "double" { auto size = QGuiApplication::primaryScreen()->physicalSize(); return std::sqrt(std::pow(size.width(), 2.0) + std::pow(size.height(), 2.0)) / (2.54 * 10.0); });
    let mut dpi = cpp!(unsafe[] -> f64 as "double" { return QGuiApplication::primaryScreen()->logicalDotsPerInch() / 96.0; });
    if cfg!(any(target_os = "android", target_os = "ios")) {
        dpi *= 1.2;
    }
    engine.set_property("screenSize".into(), QVariant::from(screen_size_inch));
    engine.set_property("dpiScale".into(), QVariant::from(dpi));
    engine.set_property("version".into(), QString::from(util::get_version()).into());
    engine.set_property(
        "brandDisplayName".into(),
        QString::from(brand.display_name.as_str()).into(),
    );
    engine.set_property("graphics_api".into(), util::qt_graphics_api().into());
    engine.set_object_property("main_controller".into(), ctlpinned);
    engine.set_object_property("ui_tools".into(), ui_tools_pinned);
    engine.set_object_property("settings".into(), settings_pinned);
    engine.set_object_property("render_queue".into(), rqpinned);
    engine.set_object_property("filesystem".into(), fspinned);
    {
        let mut ui = ui_tools.borrow_mut();
        ui.engine_ptr = Some(&mut engine as *mut _);
        let mobile_default = cfg!(any(target_os = "android", target_os = "ios"))
            || std::env::var("GYROFLOW_MOBILE_UI_TEST").as_deref() == Ok("1");
        let theme = gyroflow_core::settings::get_u64("theme", if mobile_default { 0 } else { 1 });
        ui.set_theme(theme_name_from_index(theme).into());
    }

    engine.set_property("isStorePackage".into(), util::is_store_package().into());
    // Explicit desktop development preview; window size never selects the mobile product UI.
    engine.set_property("mobileUiTest".into(), (std::env::var("GYROFLOW_MOBILE_UI_TEST").as_deref() == Ok("1")).into());
    engine.set_property(
        "isMobile".into(),
        cfg!(any(target_os = "android", target_os = "ios")).into(),
    );
    engine.set_property(
        "isSandboxed".into(),
        gyroflow_core::filesystem::is_sandboxed().into(),
    );

    // Get smoothing algorithms
    engine.set_property(
        "smoothingAlgorithms".into(),
        QVariant::from(ctl.borrow().get_smoothing_algs()),
    );

    let engine_ptr = engine.cpp_ptr();

    // Load main UI
    if mobile_startup {
        ::log::debug!(target: "app", "startup stage=before_qml elapsed_ms={}", startup_started.elapsed().as_millis());
    }
    if !ui_live_reload {
        use std::path::PathBuf;
        // Try to load from disk first
        let path = (|| -> Option<String> {
            let path = if cfg!(any(target_os = "macos", target_os = "ios")) {
                PathBuf::from("../Resources/ui/main_window.qml")
            } else {
                PathBuf::from("./ui/main_window.qml")
            };
            let final_path = std::env::current_exe().ok()?.parent()?.join(path);
            if final_path.exists() {
                Some(String::from(final_path.to_str()?))
            } else {
                None
            }
        })();
        if let Some(path) = path {
            engine.load_file(path.into());
        } else {
            // Load from resources
            engine.load_url(QString::from("qrc:/src/ui/main_window.qml").into());
        }
    } else {
        engine.load_file(format!("{}/src/ui/main_window.qml", env!("CARGO_MANIFEST_DIR")).into());
        let ui_path = QString::from(format!("{}/src/ui", env!("CARGO_MANIFEST_DIR")));
        cpp!(unsafe [engine_ptr as "QQmlApplicationEngine *", ui_path as "QString"] { init_live_reload(engine_ptr, ui_path); });
    }

    if mobile_startup {
        ::log::debug!(target: "app", "startup stage=window_created elapsed_ms={}", startup_started.elapsed().as_millis());
    }
    cpp!(unsafe [] {
        #ifdef Q_OS_ANDROID
            const auto requestIfNeeded = [](const QString &permission) {
                if (QtAndroidPrivate::checkPermission(permission).result() != QtAndroidPrivate::Authorized)
                    QtAndroidPrivate::requestPermission(permission).result();
            };
            const int sdk = QNativeInterface::QAndroidApplication::sdkVersion();
            // Only request permissions that apply to this Android version, and
            // avoid relaunching permission activities for grants already held.
            requestIfNeeded(sdk >= 33 ? "android.permission.READ_MEDIA_VIDEO" : "android.permission.READ_EXTERNAL_STORAGE");
            if (sdk < 30) requestIfNeeded("android.permission.WRITE_EXTERNAL_STORAGE");
        #endif
    });
    if mobile_startup {
        ::log::debug!(target: "app", "startup stage=permissions_checked elapsed_ms={}", startup_started.elapsed().as_millis());
    }

    ctl.borrow_mut()
        .stabilizer
        .params
        .write()
        .framebuffer_inverted = util::is_opengl();

    rendering::init_log();

    engine.set_property(
        "openFileOnStart".into(),
        QUrl::from(QString::from(gyroflow_core::filesystem::path_to_url(
            &open_file,
        )))
        .into(),
    );
    engine.set_property(
        "loadPresetOnStart".into(),
        QString::from(open_preset).into(),
    );

    engine.set_property("defaultInitializedDevice".into(), QString::default().into());
    let startup_gpu_started = std::time::Instant::now();
    if let Some((name, list_name)) = core::gpu::initialize_contexts() {
        rendering::set_gpu_type_from_name(&name);
        engine.set_property(
            "defaultInitializedDevice".into(),
            QString::from(list_name).into(),
        );
    }

    let saved_physical_id =
        gyroflow_core::settings::get_str("processingDevicePhysicalId", "");
    let saved_list_name = gyroflow_core::settings::get_str("processingDevice", "");
    if let Some(selected) = ctl
        .borrow()
        .stabilizer
        .initialize_processing_device(&saved_physical_id, &saved_list_name)
    {
        rendering::set_gpu_device_info(&selected.display_name, selected.device_type);
        engine.set_property(
            "defaultInitializedDevice".into(),
            QString::from(selected.list_name.clone()).into(),
        );
        gyroflow_core::settings::set(
            "processingDevice",
            serde_json::Value::String(selected.list_name),
        );
        gyroflow_core::settings::set(
            "processingDevicePhysicalId",
            serde_json::Value::String(selected.physical_id),
        );
        gyroflow_core::settings::set(
            "processingDeviceIndex",
            serde_json::Value::from(selected.raw_index),
        );
    }

    if mobile_startup {
        ::log::debug!(target: "app", "startup stage=gpu_ready elapsed_ms={} gpu_ms={}", startup_started.elapsed().as_millis(), startup_gpu_started.elapsed().as_millis());
    }

    // Pre-load NeuFlow sessions in background while user interacts with UI
    #[cfg(feature = "neuflow-ort")]
    std::thread::spawn(|| core::neuflow::ensure_ready());
    #[cfg(neuflow_burn_enabled)]
    std::thread::spawn(|| core::neuflow_burn::ensure_ready());

    engine.exec();

    gyroflow_core::settings::flush();
    util::unregister_url_handlers();
}

#[unsafe(no_mangle)]
#[cfg(target_os = "android")]
pub extern "C" fn main(_argc: i32, _argv: *mut *mut i8) -> i32 {
    entry();
    0
}

#[cfg(not(target_os = "android"))]
fn main() {
    entry();
}
