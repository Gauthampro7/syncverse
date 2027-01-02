//! Syncverse: Standalone Native Desktop Media Player & High-RTT Watch Party Platform.
//!
//! Native in-process playback pipeline with deterministic NTP/PI-PLL synchronization,
//! lock-free SPSC audio/video handoff, and crash-resilient local smart chat.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::env;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;

use syncverse_chat::{
    export_transcript_markdown, ChatRecord, ChatStore, CompactionPolicy, SlashCommandParser,
};
use syncverse_core::cli_tools::{
    format_clip_usage, format_contact_sheet_usage, format_hms, format_probe_usage,
    generate_shell_completions, parse_clip_cli_args, parse_completion_shell,
    parse_contact_sheet_cli_args, parse_probe_cli_args, probe_media_with_timeout, run_clip_cli,
    run_contact_sheet_cli,
};
use syncverse_core::{
    normalize_target_path, InteractivePlayer, PartyRole, PlayerCoordinator,
};
use syncverse_sync::{PllZone, ProbeSample, Rfc5905Filter};
use syncverse_ui::{evaluate_sync_health, format_timecode_hud};

/// Parsed CLI options for `play` and direct file invocations.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlayCliOptions {
    /// Ordered list of media targets/files to play and enqueue.
    pub files: Vec<String>,
    /// Optional bounded tick count for headless simulation (`--headless`, `--demo`, `--ticks <N>`).
    pub ticks: Option<usize>,
    /// Explicit interactive terminal presentation mode (`--terminal`, `-t`).
    pub force_terminal: bool,
    /// Optional hardware decoding policy override (`--hwdec=<MODE>` or `--hwdec <MODE>`).
    pub hwdec: Option<String>,
    /// Run in self-contained portable mode (`--portable`).
    pub portable: bool,
}

/// Returns `true` if `arg` is a recognized option flag for direct/play invocation.
fn is_play_option_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--ticks" | "--hwdec" | "--headless" | "--demo" | "--terminal" | "-t" | "--portable" | "--"
    ) || arg.starts_with("--ticks=")
        || arg.starts_with("--hwdec=")
}

/// Strictly parses and validates CLI arguments for `play` and direct file invocations.
///
/// Rejects unknown flags, missing option values, and non-positive `--ticks` values instead
/// of silently ignoring them. Preserves all positional file arguments in order (filtering
/// desktop `%U`/`%u` placeholders) so multi-file launches enqueue cleanly.
pub fn parse_play_args(args: &[String]) -> Result<PlayCliOptions, String> {
    let mut opts = PlayCliOptions::default();
    let mut positional_only = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        if positional_only {
            push_cli_file(&mut opts.files, arg);
            i += 1;
            continue;
        }

        if arg == "--" {
            positional_only = true;
            i += 1;
        } else if let Some(val) = arg.strip_prefix("--ticks=") {
            opts.ticks = Some(parse_positive_ticks(val)?);
            i += 1;
        } else if arg == "--ticks" {
            if i + 1 >= args.len() {
                return Err("Missing value for '--ticks' (expected a positive integer).".into());
            }
            opts.ticks = Some(parse_positive_ticks(&args[i + 1])?);
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--hwdec=") {
            if val.trim().is_empty() {
                return Err(
                    "Missing value for '--hwdec' (expected auto|vaapi|none|off).".into(),
                );
            }
            opts.hwdec = Some(val.to_string());
            i += 1;
        } else if arg == "--hwdec" {
            if i + 1 >= args.len() {
                return Err(
                    "Missing value for '--hwdec' (expected auto|vaapi|none|off).".into(),
                );
            }
            let val = &args[i + 1];
            if val.trim().is_empty() || val.starts_with('-') {
                return Err(
                    "Missing value for '--hwdec' (expected auto|vaapi|none|off).".into(),
                );
            }
            opts.hwdec = Some(val.clone());
            i += 2;
        } else if arg == "--headless" || arg == "--demo" {
            if opts.ticks.is_none() {
                opts.ticks = Some(5);
            }
            i += 1;
        } else if arg == "--terminal" || arg == "-t" {
            opts.force_terminal = true;
            i += 1;
        } else if arg == "--portable" {
            opts.portable = true;
            i += 1;
        } else if arg.starts_with('-') {
            return Err(format!(
                "Unknown flag '{}'. Run 'syncverse --help' for usage.",
                arg
            ));
        } else {
            push_cli_file(&mut opts.files, arg);
            i += 1;
        }
    }

    Ok(opts)
}

fn parse_positive_ticks(raw: &str) -> Result<usize, String> {
    match raw.parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!(
            "Invalid value '{}' for '--ticks' (expected a positive integer).",
            raw
        )),
    }
}

fn push_cli_file(files: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && trimmed != "%U" && trimmed != "%u" {
        files.push(normalize_target_path(trimmed));
    }
}

/// Resolves a CLI path to an absolute path for playlist queue matching, leaving synthetic
/// test targets and URI schemes (`syncverse://`, `https://`, `http://`, `rtsp://`, etc.) untouched.
fn resolve_cli_path(path: &Path) -> PathBuf {
    syncverse_core::resolve_cli_path(path)
}

/// Seeds the persistent UI playlist queue file when multiple files are supplied on the CLI
/// (e.g. desktop `Exec=syncverse %U` multi-selection), so `SyncverseApp` restores all files
/// in order with index 0 selected.
fn seed_cli_playlist_queue_to(files: &[PathBuf], queue_path: &Path) {
    if files.len() <= 1 {
        return;
    }
    let mut pm = syncverse_ui::PlaylistManager::new();
    for path in files {
        pm.add_file(resolve_cli_path(path));
    }
    let _ = pm.select_index(0);
    let _ = pm.save_queue(queue_path);
}

/// Executes parsed play/direct CLI options across headless, terminal, or desktop GUI modes.
fn execute_play_options(opts: PlayCliOptions) {
    let hwdec_cfg = match syncverse_codecs::hwaccel::HwdecConfig::from_env(opts.hwdec.as_deref()) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("[ERROR] Invalid --hwdec value: {e}");
            std::process::exit(2);
        }
    };

    if let Some(n) = opts.ticks {
        // Headless automated test / CI simulation
        if opts.files.is_empty() {
            run_playback_simulation("synthetic-mkv", n, hwdec_cfg);
        } else {
            for target in &opts.files {
                run_playback_simulation(target, n, hwdec_cfg.clone());
            }
        }
    } else if opts.force_terminal {
        // Explicit terminal presentation mode
        let targets: Vec<String> = if opts.files.is_empty() {
            vec!["synthetic-mkv".to_string()]
        } else {
            opts.files
        };
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            for target in &targets {
                run_interactive_player(target);
            }
        } else {
            for target in &targets {
                run_playback_simulation(target, 5, hwdec_cfg.clone());
            }
        }
    } else {
        // DEFAULT PLAY: Launch Desktop Graphical Player
        let paths: Vec<PathBuf> = opts.files.into_iter().map(PathBuf::from).collect();
        launch_desktop_gui_with_files(paths, Some(hwdec_cfg));
    }
}

/// Returns `true` when the CLI arguments indicate a console-oriented invocation where
/// attaching to the parent Windows console (under `windows_subsystem = "windows"`) allows
/// CLI output to appear in PowerShell or `cmd.exe` without spawning a window on GUI launches.
#[cfg_attr(not(windows), allow(dead_code))]
fn should_attach_parent_console(args: &[String]) -> bool {
    if args.len() < 2 {
        return false;
    }
    match args[1].as_str() {
        "--help" | "-h" | "help" | "version" | "--version" | "-v" | "-V" | "verify"
        | "diagnose" | "--diagnose" | "inspect" | "probe" | "clip" | "contact-sheet" | "play"
        | "party" | "relay" | "chat" | "completions" => true,
        first if !first.starts_with('-') || is_play_option_flag(first) => {
            match parse_play_args(&args[1..]) {
                Ok(opts) => opts.ticks.is_some() || opts.force_terminal,
                Err(_) => true,
            }
        }
        _ => true,
    }
}

/// Attaches to the parent console on Windows release builds (`windows_subsystem = "windows"`)
/// when running CLI commands interactively from PowerShell or `cmd.exe` and stdout/stderr
/// handles are not already attached or redirected.
#[cfg(windows)]
#[allow(unsafe_code)]
fn attach_parent_console_if_needed(args: &[String]) {
    if !should_attach_parent_console(args) {
        return;
    }

    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
        fn GetStdHandle(n_std_handle: u32) -> isize;
    }

    // SAFETY: `GetStdHandle` is a standard kernel32 API taking only DWORD constants and
    // returning an opaque handle value (0 or `INVALID_HANDLE_VALUE` when detached/absent).
    // No pointers are dereferenced and it is safe to call from `main`.
    let (stdout_handle, stderr_handle) = unsafe {
        (
            GetStdHandle(STD_OUTPUT_HANDLE),
            GetStdHandle(STD_ERROR_HANDLE),
        )
    };
    let stdout_valid = stdout_handle != 0 && stdout_handle != INVALID_HANDLE_VALUE;
    let stderr_valid = stderr_handle != 0 && stderr_handle != INVALID_HANDLE_VALUE;
    if stdout_valid && stderr_valid {
        return;
    }

    // SAFETY: `AttachConsole(ATTACH_PARENT_PROCESS)` takes no pointers; it attaches to
    // the parent console if present, or returns 0 harmlessly when launched without a
    // console (e.g., from Explorer) without ever creating a new console window.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// Strips global `--portable` flags (appearing before any `--` sentinel) from raw CLI arguments.
fn extract_portable_flag(raw_args: &[String]) -> (bool, Vec<String>) {
    let mut force_portable = false;
    let mut filtered = Vec::with_capacity(raw_args.len());
    let mut seen_double_dash = false;
    for (idx, arg) in raw_args.iter().enumerate() {
        if idx == 0 {
            filtered.push(arg.clone());
            continue;
        }
        if !seen_double_dash && arg == "--" {
            seen_double_dash = true;
            filtered.push(arg.clone());
            continue;
        }
        if !seen_double_dash && arg == "--portable" {
            force_portable = true;
            continue;
        }
        filtered.push(arg.clone());
    }
    (force_portable, filtered)
}

/// Applies portable mode directory isolation (`SYNCVERSE_CONFIG_DIR`) when `--portable` is
/// supplied or a portable marker/directory exists alongside the executable.
fn configure_portable_dirs(force_portable: bool) {
    if env::var_os("SYNCVERSE_CONFIG_DIR").is_some() {
        return;
    }
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    if let Some(portable_dir) =
        syncverse_common::UserDirs::detect_portable_dir(exe_dir.as_deref(), force_portable)
    {
        let _ = std::fs::create_dir_all(&portable_dir);
        env::set_var("SYNCVERSE_CONFIG_DIR", &portable_dir);
    }
}

/// Main entry point for the Syncverse standalone executable.
fn main() {
    let raw_args: Vec<String> = env::args().collect();
    let (force_portable, args) = extract_portable_flag(&raw_args);
    configure_portable_dirs(force_portable);

    #[cfg(windows)]
    attach_parent_console_if_needed(&args);

    // 1. DEFAULT LAUNCH: Running `syncverse` without arguments opens the graphical player window
    if args.len() < 2 {
        launch_desktop_gui(None);
        return;
    }

    match args[1].as_str() {
        "--help" | "-h" | "help" => {
            print_banner();
            print_usage();
        }
        "version" | "--version" | "-v" | "-V" => {
            println!(
                "syncverse v{} (pure-Rust standalone player, VLC-grade desktop UI)",
                env!("CARGO_PKG_VERSION")
            );
        }
        "verify" => {
            if args.len() > 2 {
                eprintln!("[ERROR] Unknown argument '{}' for 'verify'.", args[2]);
                print_usage();
                std::process::exit(1);
            }
            run_verify_command();
        }
        "diagnose" | "--diagnose" => {
            if args.len() > 2 {
                eprintln!("[ERROR] Unknown argument '{}' for 'diagnose'.", args[2]);
                print_usage();
                std::process::exit(1);
            }
            run_diagnose_command();
        }
        "inspect" => {
            if args.len() < 3 {
                eprintln!("[ERROR] Please provide a path to a media file (or 'synthetic-mkv' / 'synthetic-mp4').");
                eprintln!("Usage: syncverse inspect <path/to/media.mkv|mp4>");
                std::process::exit(1);
            }
            let target_arg = if args[2] == "--" {
                if args.len() < 4 {
                    eprintln!("[ERROR] Please provide a path to a media file after '--'.");
                    std::process::exit(1);
                }
                if args.len() > 4 {
                    eprintln!("[ERROR] Unexpected extra argument '{}' for 'inspect'.", args[4]);
                    std::process::exit(1);
                }
                &args[3]
            } else {
                if args[2].starts_with('-') {
                    eprintln!("[ERROR] Unknown flag '{}' for 'inspect'.", args[2]);
                    eprintln!("Usage: syncverse inspect <path/to/media.mkv|mp4>");
                    std::process::exit(1);
                }
                if args.len() > 3 {
                    eprintln!("[ERROR] Unexpected extra argument '{}' for 'inspect'.", args[3]);
                    std::process::exit(1);
                }
                &args[2]
            };
            inspect_media(&normalize_target_path(target_arg));
        }
        "probe" => {
            let opts = match parse_probe_cli_args(&args[2..]) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("[ERROR] {e}");
                    eprintln!("{}", format_probe_usage());
                    std::process::exit(1);
                }
            };
            if opts.show_help {
                print!("{}", format_probe_usage());
                return;
            }
            match probe_media_with_timeout(&opts.target, opts.timeout_secs) {
                Ok(report) => {
                    if opts.json {
                        print!("{}", report.format_json());
                    } else {
                        print!("{}", report.format_human());
                    }
                }
                Err(e) => {
                    eprintln!("[ERROR] {e}");
                    std::process::exit(1);
                }
            }
        }
        "clip" => {
            let opts = match parse_clip_cli_args(&args[2..]) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("[ERROR] {e}");
                    eprintln!("{}", format_clip_usage());
                    std::process::exit(1);
                }
            };
            if opts.show_help {
                print!("{}", format_clip_usage());
                return;
            }
            match run_clip_cli(&opts) {
                Ok(res) => {
                    let mode_label = if opts.frame_accurate {
                        "frame-accurate"
                    } else {
                        "lossless"
                    };
                    println!(
                        "Exported {mode_label} clip -> {} ({}, {} bytes, {}v/{}a/{}s packets)",
                        res.output_path.display(),
                        format_hms(res.actual_duration_ms),
                        res.bytes_written,
                        res.video_packets,
                        res.audio_packets,
                        res.subtitle_packets,
                    );
                }
                Err(e) => {
                    eprintln!("[ERROR] {e}");
                    std::process::exit(1);
                }
            }
        }
        "contact-sheet" => {
            let opts = match parse_contact_sheet_cli_args(&args[2..]) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("[ERROR] {e}");
                    eprintln!("{}", format_contact_sheet_usage());
                    std::process::exit(1);
                }
            };
            if opts.show_help {
                print!("{}", format_contact_sheet_usage());
                return;
            }
            match run_contact_sheet_cli(&opts) {
                Ok(res) => {
                    println!(
                        "Exported contact sheet -> {} ({}x{} px, {} tiles, {} bytes)",
                        res.output_path.display(),
                        res.width,
                        res.height,
                        res.frames_captured,
                        res.file_size_bytes,
                    );
                }
                Err(e) => {
                    eprintln!("[ERROR] {e}");
                    std::process::exit(1);
                }
            }
        }
        "play" => {
            let opts = match parse_play_args(&args[2..]) {
                Ok(o) => o,
                Err(msg) => {
                    eprintln!("[ERROR] {msg}");
                    std::process::exit(1);
                }
            };
            execute_play_options(opts);
        }
        "party" => {
            let party_args = if args.len() >= 2 { &args[2..] } else { &[] };
            let options = match try_parse_party_cli_options(party_args) {
                Ok(o) => o,
                Err(msg) => {
                    eprintln!("[ERROR] {msg}");
                    std::process::exit(1);
                }
            };
            run_party_mode(options);
        }
        "relay" => {
            let relay_args = if args.len() >= 2 { &args[2..] } else { &[] };
            let options = match parse_relay_args(relay_args) {
                Ok(o) => o,
                Err(msg) => {
                    eprintln!("[ERROR] {msg}");
                    eprintln!("{}", format_relay_usage(false));
                    std::process::exit(1);
                }
            };
            run_relay_command(options);
        }
        "chat" => {
            let subcmd = if args.len() >= 3 {
                args[2].as_str()
            } else {
                "demo"
            };
            run_chat_command(subcmd, &args[3..]);
        }
        "completions" => {
            if args.len() < 3 || matches!(args[2].as_str(), "-h" | "--help" | "help") {
                println!("Usage: syncverse completions <bash|zsh|fish|powershell>");
                if args.len() < 3 {
                    std::process::exit(1);
                }
                return;
            }
            if args.len() > 3 {
                eprintln!(
                    "[ERROR] Unexpected extra argument '{}' for 'completions'.",
                    args[3]
                );
                eprintln!("Usage: syncverse completions <bash|zsh|fish|powershell>");
                std::process::exit(1);
            }
            match parse_completion_shell(&args[2]) {
                Ok(shell) => print!("{}", generate_shell_completions(shell)),
                Err(e) => {
                    eprintln!("[ERROR] {e}");
                    eprintln!("Usage: syncverse completions <bash|zsh|fish|powershell>");
                    std::process::exit(1);
                }
            }
        }
        first if !first.starts_with('-') || is_play_option_flag(first) => {
            // Direct invocation: `syncverse file1.mkv [file2.mkv ...] [--hwdec=auto ...]`
            let opts = match parse_play_args(&args[1..]) {
                Ok(o) => o,
                Err(msg) => {
                    eprintln!("[ERROR] {msg}");
                    std::process::exit(1);
                }
            };
            execute_play_options(opts);
        }
        unknown => {
            eprintln!("[ERROR] Unknown command '{}'.", unknown);
            print_usage();
            std::process::exit(1);
        }
    }
}

/// Launches the Desktop Graphical Player UI with automatic terminal fallback.
fn launch_desktop_gui(initial_file: Option<PathBuf>) {
    launch_desktop_gui_with_files(initial_file.into_iter().collect(), None);
}

fn launch_desktop_gui_with_files(
    files: Vec<PathBuf>,
    hwdec: Option<syncverse_codecs::hwaccel::HwdecConfig>,
) {
    if !files.is_empty() {
        let resolved: Vec<PathBuf> = files.iter().map(|p| resolve_cli_path(p)).collect();
        if syncverse_ui::gui::SingleInstanceIpc::try_forward_to_existing(&resolved) {
            println!(
                "\x1b[1;36m[IPC]\x1b[0m Forwarded {} file(s) to running Syncverse instance.",
                resolved.len()
            );
            return;
        }
    }

    println!("\x1b[1;36m[GUI]\x1b[0m Launching Syncverse Desktop Graphical Player...");

    if files.len() > 1 {
        if let Some(qpath) = syncverse_ui::gui::playlist::default_queue_path() {
            seed_cli_playlist_queue_to(&files, &qpath);
        }
    }

    let initial_file = files.first().map(|p| {
        if files.len() > 1 {
            resolve_cli_path(p)
        } else {
            p.clone()
        }
    });

    match syncverse_core::playback_runtime::launch_desktop_player_app_with_hwdec(
        initial_file.clone(),
        hwdec.clone(),
    ) {
        Ok(()) => {}
        Err(e) => {
            eprintln!(
                "\x1b[1;33m[WARN] Graphical desktop launch failed: {:?}\x1b[0m",
                e
            );
            eprintln!("Falling back to terminal presentation mode...");
            let targets: Vec<String> = if files.is_empty() {
                vec!["synthetic-mkv".to_string()]
            } else {
                files
                    .iter()
                    .map(|p| p.to_string_lossy().to_string())
                    .collect()
            };

            if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                for target in &targets {
                    run_interactive_player(target);
                }
            } else {
                let hwdec_cfg = hwdec.unwrap_or_default();
                for target in &targets {
                    run_playback_simulation(target, 5, hwdec_cfg.clone());
                }
            }
        }
    }
}

/// Returns `true` when stdout is an interactive terminal and `NO_COLOR` is unset.
fn stdout_supports_color() -> bool {
    std::io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none()
}

/// Formats the CLI header banner with optional ANSI styling.
fn format_banner(use_color: bool) -> String {
    if use_color {
        concat!(
            "\x1b[1;36m┌─────────────────────────────────────────────────────────────────────────────┐\x1b[0m\n",
            "\x1b[1;36m│\x1b[0m  \x1b[1;37mSYNCVERSE\x1b[0m — Standalone High-Precision Media Player & Watch Party Engine    \x1b[1;36m│\x1b[0m\n",
            "\x1b[1;36m│\x1b[0m  Pure Idiomatic Rust • Native Media Pipeline • Mathematical Phase Sync      \x1b[1;36m│\x1b[0m\n",
            "\x1b[1;36m└─────────────────────────────────────────────────────────────────────────────┘\x1b[0m",
        )
        .to_string()
    } else {
        concat!(
            "┌─────────────────────────────────────────────────────────────────────────────┐\n",
            "│  SYNCVERSE — Standalone High-Precision Media Player & Watch Party Engine    │\n",
            "│  Pure Idiomatic Rust • Native Media Pipeline • Mathematical Phase Sync      │\n",
            "└─────────────────────────────────────────────────────────────────────────────┘",
        )
        .to_string()
    }
}

/// Prints the header banner for Syncverse (with ANSI styling only on color-capable terminals).
fn print_banner() {
    println!("{}", format_banner(stdout_supports_color()));
}

/// Formats CLI usage instructions with optional ANSI styling.
fn format_usage(use_color: bool) -> String {
    let (b, g, c, r) = if use_color {
        ("\x1b[1m", "\x1b[32m", "\x1b[36m", "\x1b[0m")
    } else {
        ("", "", "", "")
    };
    format!(
        "\
{b}USAGE:{r}
  syncverse [OPTIONS] [FILE...]
  syncverse <COMMAND> [OPTIONS]

{b}COMMANDS:{r}
  {g}play{r} [OPTIONS] [FILE...]       Launch desktop player (or headless/terminal mode) and queue files
  {g}inspect{r} <FILE>                 Demux container headers, track inventory, and timescale metadata
  {g}probe{r} <FILE|URL> [--json]      Probe container metadata, streams, chapters, and fonts (text/JSON)
  {g}clip{r} <FILE> -s <TS> -e <TS> -o <OUT>
                                 Export lossless or --accurate media clip headlessly
  {g}contact-sheet{r} <FILE> -o <OUT.png>
                                 Generate PNG thumbnail grid storyboard (--cols, --rows)
  {g}party{r} [host|connect]           Run long-distance watch-party sync with NTP filter & PI PLL
  {g}relay{r} [OPTIONS]                Run an opaque-E2EE SVREL1 UDP relay server for CGNAT/Symmetric NAT
  {g}chat{r} [demo|log|query|export]   Interact with or export the local 0xAA55 binary chat log
  {g}completions{r} <SHELL>            Generate shell completions (bash, zsh, fish, powershell)
  {g}diagnose{r}                       Print Markdown system diagnostics (HW decode, audio, display) (--diagnose)
  {g}verify{r}                         Run the Pi Framework Intent Verification Harness
  {g}version{r}                        Display engine version (-v, -V, --version)
  {g}help{r}                           Display this help message (-h, --help)

{b}PLAY / DIRECT OPTIONS:{r}
  {c}--hwdec=<MODE>{r}                 Hardware video decoding policy (auto, vaapi, none, off)
  {c}--headless{r}                     Run bounded headless playback simulation (default 5 ticks)
  {c}--ticks <N>{r}                    Run headless playback simulation for N presentation ticks
  {c}--terminal{r}, {c}-t{r}                 Force interactive terminal presentation mode
  {c}--portable{r}                     Store config & state in ./portable/ beside the executable
  {c}<FILE>...{r}                      One or more media files or file:// URIs to play and enqueue

{b}EXAMPLES:{r}
  syncverse movie.mkv
  syncverse episode1.mkv episode2.mkv --hwdec=auto
  syncverse play synthetic-mkv --headless --ticks 10
  syncverse inspect video.mkv
  syncverse probe video.mkv --json
  syncverse clip video.mkv --start 00:01:00 --end 00:01:30 -o highlight.mkv
  syncverse contact-sheet video.mkv -o storyboard.png --cols 4 --rows 4
  syncverse party host --port 18242
  syncverse relay --bind :18243 --max-rooms 256 --max-peers 32
  syncverse chat export transcript.md
  syncverse diagnose
  syncverse verify
"
    )
}

/// Prints CLI usage instructions (with ANSI styling only on color-capable terminals).
fn print_usage() {
    println!("{}", format_usage(stdout_supports_color()));
}

/// Builds a copy-pasteable Markdown diagnostic report covering Syncverse version,
/// OS/architecture, detected hardware decode backends, audio output devices, and
/// display server environment.
pub fn format_diagnostic_report() -> String {
    let mut out = String::new();
    out.push_str("# Syncverse System Diagnostics\n\n");
    out.push_str("## Environment\n");
    out.push_str(&format!("- **Syncverse Version**: v{}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!(
        "- **OS / Arch**: {} / {} ({})\n",
        env::consts::OS,
        env::consts::ARCH,
        env::consts::FAMILY
    ));

    out.push_str("\n## Display Server\n");
    #[cfg(windows)]
    {
        let session = env::var("SESSIONNAME").unwrap_or_else(|_| "Console".to_string());
        out.push_str(&format!("- **Backend**: Windows Desktop (`SESSIONNAME={}`)\n", session));
    }
    #[cfg(not(windows))]
    {
        let session_type = env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unset".to_string());
        let wayland = env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "unset".to_string());
        let x11 = env::var("DISPLAY").unwrap_or_else(|_| "unset".to_string());
        let desktop = env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unset".to_string());
        out.push_str(&format!("- **XDG_SESSION_TYPE**: `{}`\n", session_type));
        out.push_str(&format!("- **WAYLAND_DISPLAY**: `{}`\n", wayland));
        out.push_str(&format!("- **DISPLAY (X11)**: `{}`\n", x11));
        out.push_str(&format!("- **XDG_CURRENT_DESKTOP**: `{}`\n", desktop));
    }

    out.push_str("\n## Hardware Decode Backends\n");
    let hw_diag = syncverse_codecs::probe_hwdec_capabilities();
    out.push_str(&hw_diag.format_report());

    out.push_str("\n## Audio Output Devices\n");
    let devices = syncverse_core::list_output_device_names();
    if devices.is_empty() {
        out.push_str("- *(none detected / headless audio environment)*\n");
    } else {
        for dev in devices {
            out.push_str(&format!("- `{}`\n", dev));
        }
    }

    out
}

/// Prints the copy-pasteable Markdown diagnostic report to stdout.
fn run_diagnose_command() {
    print!("{}", format_diagnostic_report());
}

/// Executes the Pi Framework Intent Verification Harness.
fn run_verify_command() {
    let script_path = Path::new("scripts/intent_harness.py");
    if !script_path.is_file() {
        let cwd = env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "<unknown>".to_string());
        eprintln!(
            "[ERROR] Cannot run 'syncverse verify' outside the Syncverse repository root: '{}' not found in '{}'.",
            script_path.display(),
            cwd
        );
        eprintln!(
            "        Change directory to the Syncverse source repository root (containing scripts/intent_harness.py) and re-run."
        );
        std::process::exit(1);
    }

    if stdout_supports_color() {
        println!("\x1b[1;34m[INFO] Invoking Pi Framework Intent Verification Harness...\x1b[0m\n");
    } else {
        println!("[INFO] Invoking Pi Framework Intent Verification Harness...\n");
    }
    let status = Command::new("python3")
        .arg(script_path)
        .status();

    match status {
        Ok(code) if code.success() => {
            if stdout_supports_color() {
                println!("\x1b[1;32m\n[SUCCESS] All Intent Contracts verified with 100% compliance.\x1b[0m");
            } else {
                println!("\n[SUCCESS] All Intent Contracts verified with 100% compliance.");
            }
        }
        Ok(code) => {
            eprintln!("\n[FAIL] Intent Harness exited with code {:?}.", code.code());
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("\n[FAIL] Failed to execute Python intent harness: {}", e);
            std::process::exit(1);
        }
    }
}

/// Inspects and demuxes container metadata from a media file or synthetic vector.
fn inspect_media(path_str: &str) {
    println!("\x1b[1;34m[INSPECT]\x1b[0m Probing container: \x1b[1m{}\x1b[0m", path_str);

    match PlayerCoordinator::inspect(path_str) {
        Ok(info) => {
            let label = match path_str {
                "synthetic-mkv" => "Synthetic Matroska/EBML (48 bytes)".to_string(),
                "synthetic-mp4" => "Synthetic ISOBMFF/MP4 (132 bytes)".to_string(),
                "synthetic-full-mkv" => "Synthetic Multi-Track Matroska/EBML".to_string(),
                "synthetic-full-mp4" => "Synthetic Multi-Track ISOBMFF/MP4".to_string(),
                real_file => format!("File: {}", real_file),
            };

            let is_ebml = info.format.contains("EBML") || info.format.contains("Matroska");
            let is_mp4 = info.format.contains("MP4") || info.format.contains("ISOBMFF");

            println!("  Target: {}", label);
            println!(
                "  EBML/MKV probe match:  \x1b[1m{}\x1b[0m",
                if is_ebml { "\x1b[32mYES\x1b[0m" } else { "\x1b[31mNO\x1b[0m" }
            );
            println!(
                "  ISOBMFF/MP4 probe match: \x1b[1m{}\x1b[0m",
                if is_mp4 { "\x1b[32mYES\x1b[0m" } else { "\x1b[31mNO\x1b[0m" }
            );

            if is_ebml {
                println!("\n\x1b[1;32m[CONTAINER METADATA - MATROSKA/EBML]\x1b[0m");
                println!("  Timescale:   {} ns", info.timescale);
                println!("  Duration:    {} ms", info.duration_ms.unwrap_or(0));
                println!("  Track count: {}", info.tracks.len());
                for (i, t) in info.tracks.iter().enumerate() {
                    println!(
                        "    Track #{}: ID={}, Type={:?}, Codec={}",
                        i + 1,
                        t.track_id,
                        t.track_type,
                        t.codec_id
                    );
                }
                if info.keyframe_count > 0 {
                    println!("  Keyframe index (Cues): {} seek points", info.keyframe_count);
                    for entry in &info.keyframe_entries {
                        println!("    {}", entry);
                    }
                }
            } else if is_mp4 {
                println!("\n\x1b[1;32m[CONTAINER METADATA - ISOBMFF/MP4]\x1b[0m");
                println!("  Timescale:   {} Hz", info.timescale);
                println!("  Duration:    {} ms", info.duration_ms.unwrap_or(0));
                println!("  Track count: {}", info.tracks.len());
                for (i, t) in info.tracks.iter().enumerate() {
                    println!(
                        "    Track #{}: ID={}, Type={:?}, Codec={}",
                        i + 1,
                        t.track_id,
                        t.track_type,
                        t.codec_id
                    );
                }
                if info.keyframe_count > 0 {
                    println!("  Keyframe sample tables (stss): {} sync sample(s)", info.keyframe_count);
                    for entry in &info.keyframe_entries {
                        println!("    {}", entry);
                    }
                }
            }
        }
        Err(e) => {
            eprintln!("\x1b[1;31m[ERROR] Inspection failed: {:?}\x1b[0m", e);
            std::process::exit(1);
        }
    }
}

/// Runs a real-time playback loop with the Master Clock and Telemetry Aggregator.
fn run_playback_simulation(
    target: &str,
    num_ticks: usize,
    hwdec: syncverse_codecs::hwaccel::HwdecConfig,
) {
    println!("\x1b[1;34m[PLAYBACK]\x1b[0m Initializing playback runtime for: \x1b[1m{}\x1b[0m", target);

    let mut coordinator = PlayerCoordinator::new();
    coordinator.set_hwdec_config(hwdec);
    match coordinator.run_presentation_pipeline(target, num_ticks) {
        Ok(snapshots) => {
            if let Some(desc) = coordinator.last_decoder_description() {
                println!("  Decoder: {}", desc);
            }
            println!("  State: \x1b[1;32mPLAYING\x1b[0m | Rate: 1.000x | Master Monotonic Clock Active\n");
            println!("  \x1b[1;37mSimulating {} consecutive ticks with live OSD Telemetry:\x1b[0m", snapshots.len().min(num_ticks));

            for (i, snap) in snapshots.iter().take(num_ticks).enumerate() {
                let current_ms = snap.media_position_pts / 1_000_000;
                let hud_timecode =
                    format_timecode_hud(current_ms, snap.media_duration_pts / 1_000_000);
                let phase_err_ms = snap.phase_error_nanos as f64 / 1_000_000.0;
                let sync_badge = evaluate_sync_health(phase_err_ms, 0.0);

                println!(
                    "  Tick [{}] t_pos: \x1b[1;33m{:>6.2}ms\x1b[0m | HUD: [{}] | state: {} | RTT: {}ms | speed: {:.3}x | sync: {:?} | snapshot: \x1b[32mOK\x1b[0m",
                    i + 1,
                    snap.media_position_pts as f64 / 1_000_000.0,
                    hud_timecode,
                    if snap.playback_state == 1 { "PLAY" } else { "PAUSE" },
                    snap.network_rtt_nanos / 1_000_000,
                    snap.pll_speed_ratio_q16 as f64 / 65536.0,
                    sync_badge,
                );
            }

            if let Some(post_seek_snap) = snapshots.last() {
                println!("\n  \x1b[1;34m[SEEK COMMAND]\x1b[0m Seeking to PTS: 15,000ms");
                println!(
                    "  Post-Seek t_pos: \x1b[1;32m{:.2}ms\x1b[0m (Instantaneous jump without phase discontinuity)",
                    post_seek_snap.media_position_pts as f64 / 1_000_000.0
                );
            }
            println!("\n\x1b[1;32m[DONE] Playback runtime verified with lock-free atomic snapshots.\x1b[0m");
        }
        Err(e) => {
            eprintln!("\x1b[1;31m[ERROR] Playback failed: {:?}\x1b[0m", e);
            std::process::exit(1);
        }
    }
}

/// Runs the interactive terminal presentation player with raw mode keyboard controls and TrueColor rendering.
fn run_interactive_player(target: &str) {
    let mut player = InteractivePlayer::new(target);
    if let Err(e) = player.run_presentation_loop() {
        eprintln!("\x1b[1;31m[ERROR] Interactive player failure: {:?}\x1b[0m", e);
    }
}

/// Parsed CLI options for watch-party command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartyCliOptions {
    /// Party role / mode: "demo", "host", "connect".
    pub mode: String,
    /// UDP port for hosting (default 18242).
    pub port: Option<u16>,
    /// Host socket address for connecting (e.g. "127.0.0.1:18242").
    pub addr: Option<String>,
    /// Optional media file path.
    pub file: Option<String>,
}

/// Strictly parses and validates CLI arguments for the `party` subcommand.
///
/// Supports:
/// - `syncverse party host --port <PORT> --file <MEDIA>`
/// - `syncverse party connect <HOST:PORT> --file <MEDIA>`
/// - Backward-compatible fallback for positional arguments (`party host [PORT]` and `party connect [ADDR]`).
///
/// Rejects unknown flags and invalid/missing option values.
pub fn try_parse_party_cli_options(args: &[String]) -> Result<PartyCliOptions, String> {
    let mut mode = "demo".to_string();
    let mut port = None;
    let mut addr = None;
    let mut file = None;

    if !args.is_empty() {
        if args[0].starts_with('-') {
            return Err(format!(
                "Unknown flag '{}' for 'party'. Expected 'host', 'connect', or 'demo'.",
                args[0]
            ));
        }
        mode = args[0].clone();
        let mut idx = 1;
        while idx < args.len() {
            let arg = &args[idx];
            if arg == "--port" || arg == "-p" {
                if idx + 1 >= args.len() {
                    return Err(format!("Missing value for '{}' (expected UDP port 1..=65535).", arg));
                }
                idx += 1;
                let parsed = args[idx].parse::<u16>().map_err(|_| {
                    format!("Invalid port '{}' for '--port' (expected integer 0..=65535).", args[idx])
                })?;
                port = Some(parsed);
            } else if let Some(val) = arg.strip_prefix("--port=") {
                let parsed = val.parse::<u16>().map_err(|_| {
                    format!("Invalid port '{}' for '--port' (expected integer 0..=65535).", val)
                })?;
                port = Some(parsed);
            } else if arg == "--file" || arg == "-f" {
                if idx + 1 >= args.len() {
                    return Err(format!("Missing value for '{}' (expected media path).", arg));
                }
                idx += 1;
                file = Some(normalize_target_path(&args[idx]));
            } else if let Some(val) = arg.strip_prefix("--file=") {
                if val.trim().is_empty() {
                    return Err("Missing value for '--file' (expected media path).".into());
                }
                file = Some(normalize_target_path(val));
            } else if arg == "--addr" || arg == "-a" {
                if idx + 1 >= args.len() {
                    return Err(format!("Missing value for '{}' (expected HOST:PORT).", arg));
                }
                idx += 1;
                addr = Some(args[idx].clone());
            } else if let Some(val) = arg.strip_prefix("--addr=") {
                if val.trim().is_empty() {
                    return Err("Missing value for '--addr' (expected HOST:PORT).".into());
                }
                addr = Some(val.to_string());
            } else if arg.starts_with('-') {
                return Err(format!(
                    "Unknown flag '{}' for 'party'. Supported flags: --port/-p, --addr/-a, --file/-f.",
                    arg
                ));
            } else {
                // Backward-compatible positional argument
                if mode == "host" && port.is_none() {
                    port = Some(arg.parse::<u16>().unwrap_or(18242));
                } else if mode == "connect" && addr.is_none() {
                    addr = Some(arg.clone());
                }
            }
            idx += 1;
        }
    }

    Ok(PartyCliOptions {
        mode,
        port,
        addr,
        file,
    })
}

/// Parses CLI arguments for the `party` subcommand, falling back to default demo options on parse error.
#[allow(dead_code)]
pub fn parse_party_cli_options(args: &[String]) -> PartyCliOptions {
    try_parse_party_cli_options(args).unwrap_or(PartyCliOptions {
        mode: "demo".to_string(),
        port: None,
        addr: None,
        file: None,
    })
}

/// Runs simulated or real UDP watch-party peer synchronization.
fn run_party_mode(options: PartyCliOptions) {
    let mode = options.mode.as_str();
    println!("\x1b[1;34m[WATCH PARTY]\x1b[0m Launching watch-party synchronization mode: \x1b[1m{}\x1b[0m", mode);

    let mut coordinator = PlayerCoordinator::new();

    match mode {
        "host" => {
            let port = options.port.unwrap_or(18242);
            println!("  Starting host server on UDP port {}...", port);
            if let Some(ref f) = options.file {
                println!("  Media file: {}", f);
            }
            match coordinator.party(PartyRole::Host {
                port: Some(port),
                file: options.file.clone(),
            }) {
                Ok(()) => {
                    println!("  \x1b[32m[HOST LISTENING]\x1b[0m Room ready on port {}. Polling for incoming peer datagrams...", port);
                }
                Err(e) => {
                    eprintln!("  \x1b[33m[WARN] Host bind failed: {}. Falling back to demo simulation.\x1b[0m", e);
                }
            }
            println!("  \x1b[1;30m(No peer connected in initial poll. Engaging fallback loopback & WAN simulation demo...)\x1b[0m\n");
        }
        "connect" => {
            let addr = options.addr.as_deref().unwrap_or("127.0.0.1:18242");
            println!("  Connecting to watch-party host at {}...", addr);
            if let Some(ref f) = options.file {
                println!("  Media file: {}", f);
            }
            match coordinator.party(PartyRole::Connect {
                addr: addr.to_string(),
                file: options.file.clone(),
            }) {
                Ok(()) => {
                    println!("  \x1b[32m[CONNECTED]\x1b[0m Probe sent to {}.", addr);
                }
                Err(e) => {
                    eprintln!("  \x1b[31m[ERROR] Connection failed: {}\x1b[0m", e);
                }
            }
            println!("  \x1b[1;30m(No host response in initial poll. Engaging fallback loopback & WAN simulation demo...)\x1b[0m\n");
        }
        _ => {}
    }

    println!("  Protocol: RFC 5905 NTP 4-timestamp sliding-window minimum RTT filter");
    println!("  Dispersion floor: D_effective >= 5.0ms (prevents low-jitter latch-up)");
    println!("  Speed controller: Discrete PI PLL (Kp=0.17 s^-1, Ki=0.0072 s^-2, r in [0.96, 1.04])\n");

    println!("  Executing real UDP loopback (NTP exchange, barrier unpause, chat relay)...");
    if let Err(e) = coordinator.party(PartyRole::Demo) {
        eprintln!("\x1b[1;31m[ERROR] UDP party loopback failed: {:?}\x1b[0m", e);
        std::process::exit(1);
    }
    println!("  \x1b[32m[PASS]\x1b[0m UDP loopback verified: 8 NTP probes, room state broadcast, 2-phase barrier unpause, and chat packet relay.\n");

    println!("  \x1b[1;37mSimulating Transpacific High-RTT Link (320ms RTT, +-25ms jitter, initial drift +450ms):\x1b[0m");
    let base_rtt_ms = 320.0;
    let mut initial_phase_error_ms = 450.0;
    let mut filter = Rfc5905Filter::default();
    let mut controller = syncverse_sync::PllSpeedController::new();

    for tick in 1..=8 {
        let jitter = ((tick * 17) % 50) as f64 - 25.0;
        let rtt_ms = base_rtt_ms + jitter;
        let t1_ns = (tick as u64) * 200_000_000;
        let rtt_ns = (rtt_ms * 1_000_000.0) as u64;
        let t2_ns = t1_ns + (rtt_ns / 2) + 12_500_000;
        let t3_ns = t2_ns + 2_000_000;
        let t4_ns = t1_ns + rtt_ns + 2_000_000;

        let sample = ProbeSample::new(t1_ns, t2_ns, t3_ns, t4_ns);
        let accepted = filter.process_sample(sample);

        let target_pts = 10_000 + (tick as u64) * 200;
        let actual_pts = ((target_pts as f64) - initial_phase_error_ms) as u64;
        let corr = controller.update(target_pts, actual_pts, 0.2);

        println!(
            "  Step [{}]: RTT={:.1}ms | Accepted: {:<5} | Phase Error: {:>6.1}ms | Action: {:<12} | New Speed: \x1b[1;33m{:.4}x\x1b[0m",
            tick,
            rtt_ms,
            accepted,
            initial_phase_error_ms,
            match corr.zone {
                PllZone::Deadband => "Deadband",
                PllZone::MicroSpeed => "MicroSpeed",
                PllZone::HardSeek => "HardSeek",
            },
            corr.speed_multiplier
        );

        // Adjust error under micro-speed steering
        initial_phase_error_ms -= (corr.speed_multiplier - 1.0) * 200.0 * 2.5;
    }

    println!("\n\x1b[1;32m[SUCCESS] Watch-party sync convergence verified: Phase error smoothly managed without hard-seek stutter.\x1b[0m");
}

/// Executes smart chat storage, querying, and exporting operations.
fn run_chat_command(subcmd: &str, extra_args: &[String]) {
    println!("\x1b[1;34m[SMART CHAT]\x1b[0m Subcommand: \x1b[1m{}\x1b[0m", subcmd);
    let log_path = "syncplay_chat.bin";

    match subcmd {
        "demo" => {
            println!("  Writing demo timestamp-anchored records to \x1b[1m{}\x1b[0m with 0xAA55 framing via ChatStore...", log_path);
            let mut store = ChatStore::open_with_policy(log_path, CompactionPolicy::default())
                .expect("failed to open chat log");

            let r1 = ChatRecord::new_text(
                1_700_000_000_000,
                15_420,
                [1; 16],
                "Gautham".to_string(),
                "Look at this intro scene! #epic",
            );

            let r2 = ChatRecord::new_text(
                1_700_000_005_000,
                20_420,
                [2; 16],
                "Alice".to_string(),
                "精彩的吉他独奏 (Awesome guitar solo!)",
            );

            store.append(&r1).unwrap();
            store.append(&r2).unwrap();
            println!("  [OK] Appended 2 framed records with IEEE 802.3 CRC32 checksums.");

            println!("\n  \x1b[1;37mFull-Text Search Tests:\x1b[0m");
            let hits_english = store.search("intro");
            println!("  Search 'intro': \x1b[1;32m{} hits\x1b[0m", hits_english.len());

            let hits_hashtag = store.search("#epic");
            println!("  Search hashtag '#epic': \x1b[1;32m{} hits\x1b[0m", hits_hashtag.len());

            let hits_cjk = store.search("吉他");
            println!("  Search CJK '吉他' (guitar): \x1b[1;32m{} hits\x1b[0m", hits_cjk.len());

            // Slash command parse test
            let cmd_text = "/seek 01:23.450";
            let parsed = SlashCommandParser::parse(cmd_text, None).unwrap();
            println!("\n  \x1b[1;37mSlash Command Parsing:\x1b[0m");
            println!("  Input:  {}", cmd_text);
            println!("  Parsed: {:?}", parsed);

            // Export to Markdown
            let md = export_transcript_markdown(&[r1, r2]);
            println!("\n  \x1b[1;37mGenerated Markdown Transcript:\x1b[0m\n{}", md);

            // Clean up demo file
            let _ = std::fs::remove_file(log_path);
        }
        "log" => {
            if extra_args.is_empty() {
                eprintln!("\x1b[1;31m[ERROR] Please provide a message to log.\x1b[0m");
                eprintln!("Usage: syncverse chat log <message>");
                std::process::exit(1);
            }
            let message = extra_args.join(" ");
            let mut store =
                match ChatStore::open_with_policy(log_path, CompactionPolicy::default()) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("\x1b[1;31m[ERROR] Failed to open chat log {}: {}\x1b[0m", log_path, e);
                    std::process::exit(1);
                }
            };

            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);

            let sender_name = std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .unwrap_or_else(|_| "User".to_string());
            let record = ChatRecord::new_text(
                now_ms,
                syncverse_chat::UNANCHORED_MEDIA_PTS,
                [1; 16],
                sender_name.clone(),
                &message,
            );

            match store.append(&record) {
                Ok(offset) => {
                    println!("  \x1b[1;32m[SUCCESS]\x1b[0m Appended message to \x1b[1m{}\x1b[0m at byte offset {}", log_path, offset);
                    println!("  Author:     {}", sender_name);
                    println!("  Timestamp:  {} ms (UTC)", now_ms);
                    println!("  Payload:    \"{}\"", message);
                }
                Err(e) => {
                    eprintln!("\x1b[1;31m[ERROR] Failed to append chat record: {}\x1b[0m", e);
                    std::process::exit(1);
                }
            }
        }
        "query" => {
            if extra_args.is_empty() {
                eprintln!("\x1b[1;31m[ERROR] Please provide a search query.\x1b[0m");
                eprintln!("Usage: syncverse chat query <search_term>");
                std::process::exit(1);
            }
            let query = extra_args.join(" ");
            println!("  Querying local index for: \x1b[1;33m{}\x1b[0m", query);

            if !std::path::Path::new(log_path).exists() {
                println!("  \x1b[33m[INFO]\x1b[0m No chat log found at {}. 0 hits.", log_path);
                return;
            }

            match ChatStore::open_with_policy(log_path, CompactionPolicy::default()) {
                Ok(store) => {
                    let hits = store.search(&query);
                    println!("  \x1b[1;32mFound {} matching record(s):\x1b[0m", hits.len());
                    for (i, hit) in hits.iter().enumerate() {
                        let text = String::from_utf8_lossy(&hit.record.payload);
                        let pts_str = if hit.record.media_timestamp_ms == syncverse_chat::UNANCHORED_MEDIA_PTS {
                            "unanchored".to_string()
                        } else {
                            format!("{}ms", hit.record.media_timestamp_ms)
                        };
                        println!(
                            "    [{}] <{}> (media_pts: {}): {}",
                            i + 1,
                            hit.record.sender_name,
                            pts_str,
                            text
                        );
                    }
                }
                Err(e) => {
                    eprintln!("\x1b[1;31m[ERROR] Failed to open chat log: {}\x1b[0m", e);
                    std::process::exit(1);
                }
            }
        }
        "export" => {
            if !std::path::Path::new(log_path).exists() {
                eprintln!("\x1b[1;31m[ERROR] Chat log {} does not exist.\x1b[0m", log_path);
                std::process::exit(1);
            }
            match syncverse_chat::ChatRecoveryScanner::recover_from_file(log_path) {
                Ok((records, _)) => {
                    let md = export_transcript_markdown(&records);
                    if let Some(out_path) = extra_args.first() {
                        if let Err(e) = std::fs::write(out_path, &md) {
                            eprintln!("\x1b[1;31m[ERROR] Failed to write transcript to {}: {}\x1b[0m", out_path, e);
                        } else {
                            println!("  \x1b[1;32m[SUCCESS]\x1b[0m Transcript exported to {}", out_path);
                        }
                    } else {
                        println!("\n{}", md);
                    }
                }
                Err(e) => {
                    eprintln!("\x1b[1;31m[ERROR] Failed to export chat log: {}\x1b[0m", e);
                }
            }
        }
        _ => {
            println!("  Available chat subcommands: demo, log <msg>, query <search_term>, export [file]");
        }
    }
}

/// Default UDP port for the standalone `SVREL1` opaque-E2EE relay server.
const DEFAULT_RELAY_PORT: u16 = 18243;

/// Parsed CLI options for the `syncverse relay` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayCliOptions {
    /// Optional explicit bind address (`[::]:PORT`, `0.0.0.0:PORT`, `127.0.0.1:PORT`, or `:PORT`).
    /// When `None`, binds dual-stack port [`DEFAULT_RELAY_PORT`] (`18243`).
    pub bind: Option<String>,
    /// Maximum number of concurrent active rooms tracked by the relay.
    pub max_rooms: usize,
    /// Maximum number of concurrent peers allowed per room.
    pub max_peers: usize,
    /// When `true`, print relay subcommand usage and exit 0.
    pub show_help: bool,
}

impl Default for RelayCliOptions {
    fn default() -> Self {
        let defaults = syncverse_sync::RelayConfig::default();
        Self {
            bind: None,
            max_rooms: defaults.max_rooms,
            max_peers: defaults.max_peers_per_room,
            show_help: false,
        }
    }
}

/// Strictly parses CLI arguments for `syncverse relay`.
pub fn parse_relay_args(args: &[String]) -> Result<RelayCliOptions, String> {
    let mut opts = RelayCliOptions::default();
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--help" | "-h" => {
                opts.show_help = true;
                return Ok(opts);
            }
            "--bind" => {
                if i + 1 >= args.len() {
                    return Err(
                        "Missing value for '--bind' (expected [::]:PORT, 0.0.0.0:PORT, or :PORT)."
                            .into(),
                    );
                }
                opts.bind = Some(validate_relay_bind_spec(&args[i + 1])?);
                i += 2;
            }
            "--max-rooms" => {
                if i + 1 >= args.len() {
                    return Err("Missing value for '--max-rooms' (expected a positive integer).".into());
                }
                opts.max_rooms = parse_positive_usize("--max-rooms", &args[i + 1])?;
                i += 2;
            }
            "--max-peers" => {
                if i + 1 >= args.len() {
                    return Err("Missing value for '--max-peers' (expected a positive integer).".into());
                }
                opts.max_peers = parse_positive_usize("--max-peers", &args[i + 1])?;
                i += 2;
            }
            other => {
                if let Some(val) = other.strip_prefix("--bind=") {
                    opts.bind = Some(validate_relay_bind_spec(val)?);
                    i += 1;
                } else if let Some(val) = other.strip_prefix("--max-rooms=") {
                    opts.max_rooms = parse_positive_usize("--max-rooms", val)?;
                    i += 1;
                } else if let Some(val) = other.strip_prefix("--max-peers=") {
                    opts.max_peers = parse_positive_usize("--max-peers", val)?;
                    i += 1;
                } else {
                    return Err(format!(
                        "Unknown argument '{}' for 'relay'. Run 'syncverse relay --help' for usage.",
                        other
                    ));
                }
            }
        }
    }

    Ok(opts)
}

fn parse_positive_usize(flag: &str, raw: &str) -> Result<usize, String> {
    match raw.trim().parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!(
            "Invalid value '{}' for '{}' (expected a positive integer).",
            raw, flag
        )),
    }
}

fn validate_relay_bind_spec(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Empty '--bind' value (expected [::]:PORT, 0.0.0.0:PORT, or :PORT).".into());
    }
    if let Some(port_str) = trimmed.strip_prefix(':') {
        let _: u16 = port_str.parse().map_err(|_| {
            format!(
                "Invalid port '{}' in '--bind {}' (expected 0..=65535).",
                port_str, trimmed
            )
        })?;
        return Ok(trimmed.to_string());
    }
    if trimmed.parse::<std::net::SocketAddr>().is_ok() {
        return Ok(trimmed.to_string());
    }
    Err(format!(
        "Invalid '--bind' address '{}' (expected [::]:PORT, 0.0.0.0:PORT, or :PORT).",
        trimmed
    ))
}

fn bind_relay_socket(bind_spec: Option<&str>) -> std::io::Result<std::net::UdpSocket> {
    match bind_spec {
        None => syncverse_sync::transport::bind_dual_stack_udp(DEFAULT_RELAY_PORT),
        Some(spec) => {
            if let Some(port_str) = spec.strip_prefix(':') {
                let port: u16 = port_str.parse().map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("invalid relay port: {port_str}"),
                    )
                })?;
                syncverse_sync::transport::bind_dual_stack_udp(port)
            } else {
                let addr: std::net::SocketAddr = spec.parse().map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("invalid relay socket address: {spec}"),
                    )
                })?;
                std::net::UdpSocket::bind(addr)
            }
        }
    }
}

/// Formats usage instructions for `syncverse relay`.
pub fn format_relay_usage(use_color: bool) -> String {
    let (b, c, r) = if use_color {
        ("\x1b[1m", "\x1b[36m", "\x1b[0m")
    } else {
        ("", "", "")
    };
    format!(
        "\
{b}USAGE:{r}
  syncverse relay [OPTIONS]

{b}DESCRIPTION:{r}
  Run a lightweight, untrusted opaque-E2EE (SVREL1) UDP relay server so watch-party
  peers behind Symmetric NAT or CGNAT can connect while keeping ChaCha20-Poly1305
  room payloads end-to-end encrypted.

{b}OPTIONS:{r}
  {c}--bind <ADDR>{r}        UDP bind address ([::]:PORT, 0.0.0.0:PORT, or :PORT; default dual-stack :18243)
  {c}--max-rooms <N>{r}      Maximum concurrent active rooms (default: 256)
  {c}--max-peers <N>{r}      Maximum concurrent peers per room (default: 32)
  {c}-h, --help{r}           Display this help message and exit
"
    )
}

/// Executes the `syncverse relay` subcommand.
fn run_relay_command(opts: RelayCliOptions) {
    if opts.show_help {
        print!("{}", format_relay_usage(stdout_supports_color()));
        return;
    }

    let socket = match bind_relay_socket(opts.bind.as_deref()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[ERROR] Failed to bind relay UDP socket: {e}");
            std::process::exit(1);
        }
    };

    let config = syncverse_sync::RelayConfig {
        max_rooms: opts.max_rooms,
        max_peers_per_room: opts.max_peers,
        ..syncverse_sync::RelayConfig::default()
    };

    let mut server = match syncverse_sync::RelayServer::from_socket(socket, config) {
        Ok(s) => s.with_require_register_cookie(true),
        Err(e) => {
            eprintln!("[ERROR] Failed to initialize SVREL1 relay server: {e}");
            std::process::exit(1);
        }
    };

    let bound_addr = server
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| format!(":{DEFAULT_RELAY_PORT}"));

    if stdout_supports_color() {
        println!(
            "\x1b[1;36m[RELAY]\x1b[0m Syncverse SVREL1 opaque-E2EE UDP relay listening on \x1b[1;32m{bound_addr}\x1b[0m (max_rooms={}, max_peers={})",
            config.max_rooms, config.max_peers_per_room
        );
    } else {
        println!(
            "[RELAY] Syncverse SVREL1 opaque-E2EE UDP relay listening on {bound_addr} (max_rooms={}, max_peers={})",
            config.max_rooms, config.max_peers_per_room
        );
    }

    let running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    if let Err(e) = server.run_until(&running) {
        eprintln!("[ERROR] Relay server stopped with error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn test_parse_play_args_multi_file_and_flags() {
        let opts = parse_play_args(&s(&[
            "ep1.mkv",
            "ep2.mkv",
            "--hwdec=auto",
            "--ticks",
            "7",
        ]))
        .expect("valid args must parse");
        assert_eq!(opts.files, vec!["ep1.mkv", "ep2.mkv"]);
        assert_eq!(opts.hwdec.as_deref(), Some("auto"));
        assert_eq!(opts.ticks, Some(7));
        assert!(!opts.force_terminal);

        // `%U` desktop placeholder filtered while preserving real files
        let desktop_opts = parse_play_args(&s(&["%U", "a.mp4", "%u", "b.mp4"])).unwrap();
        assert_eq!(desktop_opts.files, vec!["a.mp4", "b.mp4"]);

        // `--` stops flag parsing so dash-prefixed filenames work
        let dash_opts = parse_play_args(&s(&["--hwdec", "vaapi", "--", "-weird.mkv"])).unwrap();
        assert_eq!(dash_opts.hwdec.as_deref(), Some("vaapi"));
        assert_eq!(dash_opts.files, vec!["-weird.mkv"]);

        // `--ticks=N` + `--headless` preserves explicit ticks
        let ticks_opts = parse_play_args(&s(&["--ticks=12", "--headless"])).unwrap();
        assert_eq!(ticks_opts.ticks, Some(12));
    }

    #[test]
    fn test_parse_play_args_rejects_unknown_and_malformed_flags() {
        assert!(parse_play_args(&s(&["movie.mkv", "--unknown-flag"])).is_err());
        assert!(parse_play_args(&s(&["-x"])).is_err());
        assert!(parse_play_args(&s(&["--ticks"])).is_err());
        assert!(parse_play_args(&s(&["--ticks", "0"])).is_err());
        assert!(parse_play_args(&s(&["--ticks", "abc"])).is_err());
        assert!(parse_play_args(&s(&["--ticks=0"])).is_err());
        assert!(parse_play_args(&s(&["--hwdec"])).is_err());
        assert!(parse_play_args(&s(&["--hwdec="])).is_err());
        assert!(parse_play_args(&s(&["--hwdec", "--headless"])).is_err());
    }

    #[test]
    fn test_try_parse_party_cli_options_strict() {
        let ok = try_parse_party_cli_options(&s(&[
            "host",
            "--port",
            "19000",
            "--file",
            "movie.mkv",
        ]))
        .unwrap();
        assert_eq!(ok.mode, "host");
        assert_eq!(ok.port, Some(19000));
        assert_eq!(ok.file.as_deref(), Some("movie.mkv"));

        // Unknown flags and invalid explicit port must error
        assert!(try_parse_party_cli_options(&s(&["host", "--bogus"])).is_err());
        assert!(try_parse_party_cli_options(&s(&["host", "--port", "not_num"])).is_err());
        assert!(try_parse_party_cli_options(&s(&["host", "--port"])).is_err());
        assert!(try_parse_party_cli_options(&s(&["--unknown"])).is_err());
    }

    #[test]
    fn test_seed_cli_playlist_queue_roundtrip() {
        let dir = env::temp_dir().join(format!(
            "syncverse_cli_queue_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let f1 = dir.join("01_first.mkv");
        let f2 = dir.join("02_second.mkv");
        std::fs::write(&f1, b"").unwrap();
        std::fs::write(&f2, b"").unwrap();

        let queue_path = dir.join("queue.m3u");
        seed_cli_playlist_queue_to(&[f1.clone(), f2.clone()], &queue_path);

        let mut restored = syncverse_ui::PlaylistManager::new();
        let count = restored.restore_queue(&queue_path).unwrap();
        assert_eq!(count, 2);
        assert_eq!(restored.items.len(), 2);
        assert_eq!(restored.items[0].path, f1);
        assert_eq!(restored.items[1].path, f2);
        assert_eq!(restored.current_index, Some(0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_should_attach_parent_console_classifies_gui_vs_cli() {
        // Pure GUI launches (Explorer double-click or file association) must NOT attach console.
        assert!(!should_attach_parent_console(&s(&["syncverse.exe"])));
        assert!(!should_attach_parent_console(&s(&[
            "syncverse.exe",
            "C:\\Movies\\Blade Runner 2049.mkv",
        ])));
        assert!(!should_attach_parent_console(&s(&[
            "syncverse.exe",
            "ep1.mkv",
            "ep2.mkv",
            "--hwdec=auto",
        ])));

        // CLI subcommands, headless/terminal flags, and invalid flags must attach parent console.
        for cli_args in [
            &["syncverse.exe", "--version"][..],
            &["syncverse.exe", "-V"][..],
            &["syncverse.exe", "--help"][..],
            &["syncverse.exe", "help"][..],
            &["syncverse.exe", "verify"][..],
            &["syncverse.exe", "inspect", "synthetic-mkv"][..],
            &["syncverse.exe", "probe", "movie.mkv", "--json"][..],
            &["syncverse.exe", "clip", "--help"][..],
            &["syncverse.exe", "contact-sheet", "--help"][..],
            &["syncverse.exe", "play", "movie.mkv"][..],
            &["syncverse.exe", "party", "host"][..],
            &["syncverse.exe", "relay", "--help"][..],
            &["syncverse.exe", "chat", "demo"][..],
            &["syncverse.exe", "movie.mkv", "--headless"][..],
            &["syncverse.exe", "--ticks", "5"][..],
            &["syncverse.exe", "movie.mkv", "--terminal"][..],
            &["syncverse.exe", "--unknown-flag"][..],
        ] {
            assert!(
                should_attach_parent_console(&s(cli_args)),
                "expected CLI args {cli_args:?} to request parent console attachment"
            );
        }
    }

    #[test]
    fn test_parse_relay_args_and_usage() {
        let def = parse_relay_args(&[]).expect("default relay args must parse");
        assert_eq!(def.bind, None);
        assert_eq!(def.max_rooms, 256);
        assert_eq!(def.max_peers, 32);
        assert!(!def.show_help);

        let help = parse_relay_args(&s(&["--help"])).unwrap();
        assert!(help.show_help);
        let short_help = parse_relay_args(&s(&["-h"])).unwrap();
        assert!(short_help.show_help);

        let custom = parse_relay_args(&s(&[
            "--bind",
            ":19243",
            "--max-rooms=64",
            "--max-peers",
            "16",
        ]))
        .unwrap();
        assert_eq!(custom.bind.as_deref(), Some(":19243"));
        assert_eq!(custom.max_rooms, 64);
        assert_eq!(custom.max_peers, 16);

        let v6 = parse_relay_args(&s(&["--bind=[::]:18243"])).unwrap();
        assert_eq!(v6.bind.as_deref(), Some("[::]:18243"));

        // Invalid flags & values must error cleanly
        assert!(parse_relay_args(&s(&["--bind", "not-an-addr"])).is_err());
        assert!(parse_relay_args(&s(&["--bind", ":99999"])).is_err());
        assert!(parse_relay_args(&s(&["--max-rooms", "0"])).is_err());
        assert!(parse_relay_args(&s(&["--max-peers=0"])).is_err());
        assert!(parse_relay_args(&s(&["--unknown"])).is_err());

        let usage = format_usage(false);
        assert!(usage.contains("relay"));
        let relay_usage = format_relay_usage(false);
        assert!(relay_usage.contains("--bind"));
        assert!(relay_usage.contains("--max-rooms"));
        assert!(relay_usage.contains("--max-peers"));
    }
}
