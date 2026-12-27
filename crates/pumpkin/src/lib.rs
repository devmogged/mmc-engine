#![deny(clippy::unwrap_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]
// Don't warn on event sending macros
#![recursion_limit = "512"]

#[cfg(target_os = "wasi")]
compile_error!("Compiling for WASI targets is not supported!");

use std::{
    backtrace::{Backtrace, BacktraceStatus},
    io,
    panic::PanicHookInfo,
    process::exit,
    sync::{OnceLock, atomic::Ordering},
    thread::{self, ThreadId},
};
#[cfg(not(any(unix, windows)))]
use tokio::signal::ctrl_c;
#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};
#[cfg(windows)]
use tokio::signal::windows;

use pumpkin_core::{
    CRASH_REPORT, SERVER_IS_STOPPING, SHOULD_STOP,
    crash::{CrashReport, FullBacktrace},
    stop_or_exit_server, stop_server,
};

use pumpkin_core::{
    plugin::{Plugin, PluginMetadata},
    server::Server,
};
use pumpkin_util::text::{
    TextComponent,
    color::{Color, NamedColor},
};
use std::sync::Arc;
use tracing::warn;

mod dedicated_server;
#[cfg(feature = "gametest")]
mod game_test_server;

static MAIN_THREAD: OnceLock<ThreadId> = OnceLock::new();

#[expect(
    clippy::print_stderr,
    reason = "startup arguments are parsed before logging is initialized"
)]
fn warn_unknown_startup_arg(arg: &str) {
    eprintln!("Warning: ignoring unknown startup argument {arg:?}");
}

// WARNING: All rayon calls from the tokio runtime must be non-blocking! This includes things
// like `par_iter`. These should be spawned in the the rayon pool and then passed to the tokio
// runtime with a channel! See `Level::fetch_chunks` as an example!
/// A hook that runs once the server exists, before plugins load.
pub type ServerHook = Box<dyn FnOnce(&Arc<Server>) + Send>;

/// What an embedding binary adds to a standard server start.
///
/// The stock `pumpkin` binary uses the default. A binary that links content into the server
/// (for example a modpack build) passes hooks that register that content.
#[derive(Default)]
pub struct Launch {
    /// Run in order before the server creates or loads any worlds.
    pub before_worlds_loaded: Vec<Box<dyn FnOnce() + Send>>,
    before_world_open: Vec<WorldOpenHook>,
    /// Run in order after the server is created and before any plugin loads.
    pub on_server_created: Vec<ServerHook>,
    /// Plugins compiled into this binary. They load in order, before the plugin folder.
    pub builtin_plugins: Vec<(PluginMetadata, Arc<dyn Plugin>)>,
}

type WorldOpenHook = Box<
    dyn FnOnce(&std::path::Path, &mut pumpkin_config::AdvancedConfiguration) -> std::io::Result<()>
        + Send,
>;

impl Launch {
    /// Initialize content from the root world directory before any world loads.
    #[must_use]
    pub fn before_world_open(
        mut self,
        hook: impl FnOnce(
            &std::path::Path,
            &mut pumpkin_config::AdvancedConfiguration,
        ) -> std::io::Result<()>
        + Send
        + 'static,
    ) -> Self {
        self.before_world_open.push(Box::new(hook));
        self
    }

    #[must_use]
    pub fn before_worlds_loaded(mut self, hook: impl FnOnce() + Send + 'static) -> Self {
        self.before_worlds_loaded.push(Box::new(hook));
        self
    }

    #[must_use]
    pub fn on_server_created(mut self, hook: impl FnOnce(&Arc<Server>) + Send + 'static) -> Self {
        self.on_server_created.push(Box::new(hook));
        self
    }

    #[must_use]
    pub fn builtin_plugin(mut self, metadata: PluginMetadata, plugin: impl Plugin) -> Self {
        self.builtin_plugins.push((metadata, Arc::new(plugin)));
        self
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn tune_linux_allocator() {
    // glibc `<malloc.h>` `mallopt` option constants.
    const M_TRIM_THRESHOLD: std::ffi::c_int = -1;
    const M_MMAP_THRESHOLD: std::ffi::c_int = -3;
    const M_ARENA_MAX: std::ffi::c_int = -8;

    unsafe extern "C" {
        fn mallopt(param: std::ffi::c_int, value: std::ffi::c_int) -> std::ffi::c_int;
    }

    // SAFETY: `mallopt` is invoked at startup before worker threads are spawned.
    // Fixing `M_MMAP_THRESHOLD` and `M_TRIM_THRESHOLD` disables glibc's dynamic
    // threshold inflation (which otherwise grows up to 32–64 MiB after worldgen
    // scratch allocations are freed and retains fragmented pages in RSS), while
    // capping `M_ARENA_MAX` stops 8*nproc per-thread arenas from hoarding freed memory.
    unsafe {
        let _ = mallopt(M_MMAP_THRESHOLD, 128 * 1024);
        let _ = mallopt(M_TRIM_THRESHOLD, 128 * 1024);
        let _ = mallopt(M_ARENA_MAX, 4);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
const fn tune_linux_allocator() {}

/// Starts the selected server mode, with embedding hooks for dedicated startup.
pub fn run(launch: Launch) -> ! {
    // Deliberately separate from permissive server startup: malformed inspection flags must
    // never become a normal server launch, open a world, or invoke any embedding hook.
    if let Some(options) = saved_entity_inspection_args(std::env::args_os()) {
        match options {
            Ok(options) => exit(run_saved_entity_inspection(&options)),
            Err(error) => error.exit(),
        }
    }
    tune_linux_allocator();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|error| {
            tracing::error!("Unable to start the async runtime: {error}");
            exit(1);
        });
    runtime.block_on(run_server(launch));
    exit(pumpkin_core::SERVER_EXIT_CODE.load(Ordering::Acquire));
}

async fn run_server(launch: Launch) {
    let command = match parse_startup_command(std::env::args().skip(1), warn_unknown_startup_arg) {
        Ok(command) => command,
        Err(error) => error.exit(),
    };

    initialize_runtime();
    if let Err(err) = setup_sighandler() {
        tracing::error!("Unable to setup signal handlers: {err}");
    }

    match command {
        StartupCommand::DedicatedServer(options) => dedicated_server::run(options, launch).await,
        #[cfg(feature = "gametest")]
        StartupCommand::GameTestServer(options) => {
            if let Err(error) = game_test_server::run(options).await {
                tracing::error!("{error}");
                exit(1);
            }
        }
    }
}

fn initialize_runtime() {
    let _ = MAIN_THREAD.set(thread::current().id());

    // reqwest is built with `rustls-no-provider`, so pick the ring provider (the one
    // wasmtime-wasi-http/rtc already force) before any client can be constructed.
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Initialize global Rayon thread pool with named worker threads
    let _ = rayon::ThreadPoolBuilder::new()
        .thread_name(|i| format!("Rayon-Worker-{i}"))
        .build_global();

    // Set the panic handler.
    std::panic::set_hook(Box::new(handle_panic));

    #[cfg(feature = "console-subscriber")]
    console_subscriber::init();
}

#[derive(Clone, Copy)]
enum SignalAction {
    Interrupt,
    #[cfg(any(unix, windows))]
    Shutdown,
}

fn handle_signal(action: SignalAction) {
    let already_stopping =
        SHOULD_STOP.load(Ordering::Acquire) || SERVER_IS_STOPPING.load(Ordering::Acquire);

    match action {
        SignalAction::Interrupt => {
            let message = if already_stopping {
                "Received interrupt signal while already stopping; forcing exit..."
            } else {
                "Received interrupt signal; stopping server..."
            };
            warn!(
                "{}",
                TextComponent::text(message)
                    .color_named(NamedColor::Red)
                    .to_pretty_console()
            );
            stop_or_exit_server();
        }
        #[cfg(any(unix, windows))]
        SignalAction::Shutdown => {
            if already_stopping {
                return;
            }
            warn!(
                "{}",
                TextComponent::text("Received termination signal; stopping server...")
                    .color_named(NamedColor::Red)
                    .to_pretty_console()
            );
            stop_server();
        }
    }
}

fn handle_panic(panic_info: &PanicHookInfo<'_>) {
    // Generate a crash report.
    let crash_report = {
        // We capture the backtraces here, and not in the
        // crash report, so that the backtrace doesn't show
        // the CrashReport's `new` function.
        let captured_backtrace = Backtrace::capture();
        let full_backtrace = if captured_backtrace.status() == BacktraceStatus::Captured {
            FullBacktrace::Captured
        } else {
            FullBacktrace::ForceCaptured(Backtrace::force_capture())
        };

        CrashReport::new(panic_info, captured_backtrace, full_backtrace)
    };

    let payload = panic_info.payload();

    if is_main_thread() {
        // It's the first panic;
        // We cannot gracefully shut down as the main thread
        // has panicked. However, we can still generate the crash report.

        if let Some(crash_report) = try_set_crash_report(crash_report) {
            crash_report.print_to_console();
            crash_report.save_and_log();

            tracing::error!(
                "{}",
                TextComponent::text("Aborting due to the main thread panicking.")
                    .color(Color::Named(NamedColor::Red))
                    .to_pretty_console()
            );
        } else {
            // It's a subsequent panic.
            tracing::error!(
                "{}: {}",
                TextComponent::text(
                    "The main thread panicked while stopping the server; aborting."
                )
                .color(Color::Named(NamedColor::Red))
                .bold()
                .to_pretty_console(),
                payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("<unknown>")
            );
        }

        exit(1);
    }

    if try_set_crash_report(crash_report).is_some() {
        // It's the first panic; let's stop the server.
        stop_server();
    } else {
        // It's a subsequent panic; let's just alert about it.
        tracing::error!(
            "{}: {}",
            TextComponent::text("Encountered panic while shutting down")
                .color(Color::Named(NamedColor::Red))
                .bold()
                .to_pretty_console(),
            payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("<unknown>")
        );
    }
}

fn is_main_thread() -> bool {
    Some(&thread::current().id()) == MAIN_THREAD.get()
}

/// Returns `Some` if the crash report was successfully set. That
/// means it is the first panic, and it must be logged and saved later.
///
/// Returns `None` otherwise as the panic is subsequent.
fn try_set_crash_report(crash_report: CrashReport) -> Option<&'static CrashReport> {
    if !SERVER_IS_STOPPING.load(Ordering::Acquire) && CRASH_REPORT.set(crash_report).is_ok() {
        CRASH_REPORT.get()
    } else {
        None
    }
}

// CTRL_LOGOFF_EVENT is intentionally omitted: Windows sends it to background console services
// whenever any interactive/RDP user logs off.
#[cfg(windows)]
fn setup_sighandler() -> io::Result<()> {
    let mut ctrl_c = windows::ctrl_c()?;
    let mut ctrl_break = windows::ctrl_break()?;
    let mut ctrl_close = windows::ctrl_close()?;
    let mut ctrl_shutdown = windows::ctrl_shutdown()?;

    tokio::spawn(async move {
        loop {
            let action = tokio::select! {
                Some(()) = ctrl_c.recv() => SignalAction::Interrupt,
                Some(()) = ctrl_break.recv() => SignalAction::Interrupt,
                Some(()) = ctrl_close.recv() => SignalAction::Shutdown,
                Some(()) = ctrl_shutdown.recv() => SignalAction::Shutdown,
                else => break,
            };
            handle_signal(action);
        }
    });

    Ok(())
}

#[cfg(not(any(unix, windows)))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches unix and windows setup_sighandler signature"
)]
fn setup_sighandler() -> io::Result<()> {
    tokio::spawn(async {
        while ctrl_c().await.is_ok() {
            handle_signal(SignalAction::Interrupt);
        }
    });

    Ok(())
}

#[cfg(unix)]
async fn recv_optional_signal(signal: Option<&mut Signal>) -> Option<()> {
    if let Some(sig) = signal {
        sig.recv().await
    } else {
        std::future::pending().await
    }
}

#[cfg(unix)]
fn setup_sighandler() -> io::Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut terminate = signal(SignalKind::terminate())?;
    // LXC/Proxmox (`pct stop` / `lxc-stop`) and UPS daemons send SIGPWR for graceful shutdown.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let mut power = Some(signal(SignalKind::from_raw(libc::SIGPWR))?);
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let mut power: Option<Signal> = None;

    tokio::spawn(async move {
        loop {
            let action = tokio::select! {
                Some(()) = interrupt.recv() => SignalAction::Interrupt,
                Some(()) = hangup.recv() => SignalAction::Shutdown,
                Some(()) = terminate.recv() => SignalAction::Shutdown,
                Some(()) = recv_optional_signal(power.as_mut()) => SignalAction::Shutdown,
                else => break,
            };
            handle_signal(action);
        }
    });

    Ok(())
}

#[cfg(feature = "gametest")]
use std::path::PathBuf;

use clap::Parser;

#[derive(Debug, Parser)]
#[command(name = "pumpkin --inspect-saved-entities")]
struct SavedEntityInspectionArgs {
    /// One exact, read-only synthetic Pump entity-region scratch file (never a live world).
    #[arg(long)]
    inspect_saved_entities: std::path::PathBuf,
    /// Expected SHA-256 of the explicit synthetic artifact.
    #[arg(long)]
    inspect_sha256: String,
    /// Select exactly one saved physical entity type by namespaced identifier.
    #[arg(long)]
    inspect_type: String,
    /// Optionally restrict the selected saved type to one exact UUID.
    #[arg(long)]
    inspect_uuid: Option<String>,
    /// For minecraft:item only, report one named integer custom_data field (not its other tags).
    #[arg(long)]
    inspect_item_marker: Option<String>,
}

fn saved_entity_inspection_args(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> Option<Result<SavedEntityInspectionArgs, clap::Error>> {
    let args: Vec<_> = args.into_iter().collect();
    args.iter()
        .skip(1)
        .any(|arg| arg.as_encoded_bytes().starts_with(b"--inspect-"))
        .then(|| SavedEntityInspectionArgs::try_parse_from(args))
}

fn run_saved_entity_inspection(options: &SavedEntityInspectionArgs) -> i32 {
    use std::io::Write;
    match pumpkin_world::saved_entity_inspection::inspect_saved_entities(
        &options.inspect_saved_entities,
        &options.inspect_sha256,
        &options.inspect_type,
        options.inspect_uuid.as_deref(),
        options.inspect_item_marker.as_deref(),
    ) {
        Ok(json) => i32::from(writeln!(io::stdout().lock(), "{json}").is_err()),
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "Saved entity inspection failed: {error}");
            1
        }
    }
}

/// Selects the server startup path.
#[derive(Debug, Eq, PartialEq)]
pub enum StartupCommand {
    DedicatedServer(DedicatedServerOptions),
    #[cfg(feature = "gametest")]
    GameTestServer(GameTestOptions),
}

#[cfg(feature = "gametest")]
/// Holds the options for a `GameTest` server run.
#[derive(Debug, Eq, PartialEq)]
pub struct GameTestOptions {
    pub universe: PathBuf,
    pub report: Option<PathBuf>,
    pub tests: Option<String>,
    pub verify: bool,
    pub repeat_count: i32,
    pub packs: Option<PathBuf>,
}

#[cfg(feature = "gametest")]
#[derive(Parser)]
#[command(name = "pumpkin")]
struct GameTestArgs {
    /// The path to the test server world. Only empty or marked `GameTest` folders are replaced.
    #[arg(long, default_value = "gametestserver")]
    universe: PathBuf,
    /// Exports results in a JUnit-like XML report (default: report.xml).
    #[arg(long, num_args = 0..=1, default_missing_value = "report.xml")]
    report: Option<PathBuf>,
    /// Which test(s) to run (namespaced ID selector using wildcards). Empty means run all.
    #[arg(long, num_args = 0..=1, default_missing_value = "")]
    tests: Option<String>,
    /// Runs the tests specified with `test` or `testNamespace` 100 times for each 90 degree rotation step.
    #[arg(long)]
    verify: bool,
    /// Runs each of the specified tests this many times.
    #[arg(
        long = "repeatCount",
        default_value_t = 1,
        value_parser = clap::value_parser!(i32).range(1..)
    )]
    repeat_count: i32,
    /// A folder of datapacks to include in the world.
    #[arg(long)]
    packs: Option<PathBuf>,
}

/// Holds the recognised options for dedicated startup.
#[derive(Debug, Eq, Parser, PartialEq)]
#[command(name = "pumpkin")]
pub struct DedicatedServerOptions {
    #[arg(long = "convert-world")]
    pub convert_world: Option<String>,
    #[arg(long = "init-settings", alias = "initSettings")]
    pub init_settings: bool,
}

fn parse_dedicated_args(
    args: Vec<String>,
    mut warn_unknown: impl FnMut(&str),
) -> Result<DedicatedServerOptions, clap::Error> {
    let mut known = vec!["pumpkin".to_string()];
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.next() {
        let (flag, inline_value) = arg
            .split_once('=')
            .map_or((arg.as_str(), false), |(flag, _)| (flag, true));
        match flag {
            "--convert-world" => {
                known.push(arg);
                if !inline_value {
                    known.extend(args.next_if(|value| !value.starts_with('-')));
                }
            }
            "--init-settings" | "--initSettings" => known.push(arg),
            _ => warn_unknown(&arg),
        }
    }
    DedicatedServerOptions::try_parse_from(known)
}

/// Selects `GameTest` mode when `--tests` is present and parses its options.
/// Unknown dedicated server arguments are reported through `warn_unknown`.
pub fn parse_startup_command(
    args: impl IntoIterator<Item = String>,
    warn_unknown: impl FnMut(&str),
) -> Result<StartupCommand, clap::Error> {
    let args: Vec<String> = args.into_iter().collect();
    #[cfg(feature = "gametest")]
    if args.iter().any(|arg| {
        arg == "--tests" || arg.starts_with("--tests=") || matches!(arg.as_str(), "-h" | "--help")
    }) {
        let options =
            GameTestArgs::try_parse_from(std::iter::once("pumpkin".to_string()).chain(args))?;
        return Ok(StartupCommand::GameTestServer(GameTestOptions {
            universe: options.universe,
            report: options.report,
            tests: options.tests,
            verify: options.verify,
            repeat_count: options.repeat_count,
            packs: options.packs,
        }));
    }
    parse_dedicated_args(args, warn_unknown).map(StartupCommand::DedicatedServer)
}

#[cfg(test)]
mod saved_entity_inspection_cli_tests {
    use super::*;

    #[test]
    fn inspection_flags_are_strict_and_never_fall_through_to_server_startup() {
        let args = |values: &[&str]| saved_entity_inspection_args(
            values.iter().copied().map(std::ffi::OsString::from),
        );
        assert!(args(&["pack-dev", "--init-settings"]).is_none());
        assert!(matches!(
            args(&["pack-dev", "--inspect-sha256", "wrong"]),
            Some(Err(_))
        ));
        assert!(matches!(
            args(&[
                "pack-dev", "--inspect-saved-entities", "/tmp/example",
                "--inspect-sha256", "hash", "--inspect-type", "minecraft:item",
                "--init-settings",
            ]),
            Some(Err(_))
        ));
        assert!(matches!(
            args(&[
                "pack-dev", "--inspect-saved-entities=/tmp/example",
                "--inspect-sha256=hash", "--inspect-type=minecraft:item",
            ]),
            Some(Ok(options)) if options.inspect_type == "minecraft:item"
        ));
    }
}
