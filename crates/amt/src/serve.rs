//! `amt serve` — run the web board, and install it as a per-user login service
//! so the human dashboard outlives the terminal or agent session that started
//! it (AMT-23).
//!
//! Agents never need this: the CLI and MCP open the SQLite file directly, so
//! the board being down costs a viewport, not the system. It exists because a
//! server started inside a session dies with that session, which reads to a
//! human as "Ametrite stopped".
//!
//! The web app itself ships INSIDE the binary (AMT-26): with no checkout in
//! sight, `serve` extracts the embedded copy into the per-user data dir and
//! runs that, so `brew install amt && amt serve --install` is a complete
//! board setup. A checkout, when present, still wins — dogfooders see their
//! local edits.
//!
//! Two design choices worth knowing:
//!
//! 1. **No Rust supervisor.** On Unix `serve` `exec()`s bun, replacing its own
//!    process image, so the service manager's process IS the server: signals
//!    land on it directly and no orphaned child can survive holding the port.
//!    Crash restarts come from the platform (launchd `KeepAlive`, systemd
//!    `Restart=on-failure`, a Scheduled Task's restart policy) rather than a
//!    loop we'd have to write, test, and signal-handle without dependencies.
//! 2. **Units invoke bun directly, with values resolved at install time.**
//!    `amt serve --install` finds bun, the web app, the port, and the PATH the
//!    board needs, then writes them into the unit. It deliberately does NOT
//!    make the unit run `amt serve`: on macOS the login service's executable is
//!    the TCC-responsible process, so routing through an unsigned `amt` strips
//!    bun of a Documents/Desktop grant the user already approved and the server
//!    hangs on its first read. Re-run `--install` after moving the checkout or
//!    upgrading bun.

use crate::error::{msg, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Service identity per platform. Kept parallel to the suite's convention
/// (`com.<tool>.<component>`) so the hub and peers can follow the same shape.
pub const MACOS_LABEL: &str = "com.ametrite.web";
pub const LINUX_UNIT: &str = "ametrite-web.service";
pub const WINDOWS_TASK: &str = "Ametrite Web";
pub const DEFAULT_PORT: u16 = 1776;

/// Everything `serve` needs, resolved from flags, env, and the filesystem.
#[derive(Debug, Clone)]
pub struct ServeConfig {
    /// Absolute path to `apps/web/server.ts`.
    pub app: PathBuf,
    /// Absolute path to the `bun` executable.
    pub bun: PathBuf,
    pub port: u16,
}

/// Locate `bun`, the web app, and the port.
///
/// The web app is a Bun project in the Ametrite repo, not something baked into
/// the released binary, so `serve` currently needs a checkout — resolved from
/// `--app`, then `$AMT_WEB_APP`, then by walking up from the current directory.
pub fn resolve(
    app_override: Option<&Path>,
    bun_override: Option<&Path>,
    cwd: &Path,
) -> Result<ServeConfig> {
    let app = resolve_app(
        app_override,
        std::env::var_os("AMT_WEB_APP").map(PathBuf::from),
        cwd,
        &web_data_dir()?,
    )?;
    if !app.is_file() {
        return Err(msg(format!("web app not found at {}", app.display())));
    }
    // Plain `C:\...` form, not the `\\?\C:\...` verbatim one canonicalize
    // returns: this path goes into a batch file, and cmd rejects verbatim paths.
    let app = crate::paths::canonicalize(&app).unwrap_or(app);
    let bun = match bun_override {
        Some(p) => p.to_path_buf(),
        None => find_bun()?,
    };
    if !bun.is_file() {
        return Err(msg(format!("bun not found at {}", bun.display())));
    }
    Ok(ServeConfig {
        app,
        bun,
        port: port_from_env(),
    })
}

/// `$AMT_PORT` or the default. Kept in one place so the unit, the running
/// server, and `doctor`'s advertised `ui` URL can never disagree.
pub fn port_from_env() -> u16 {
    parse_port(std::env::var("AMT_PORT").ok().as_deref())
}

/// The `AMT_PORT` parse, which must agree with `apps/web/server.ts`: anything
/// unparseable, empty, out of u16 range, or 0 falls back to the default, and
/// surrounding whitespace is ignored. A disagreement made AMT-40's stop step
/// look for the board on a port it never bound.
pub fn parse_port(raw: Option<&str>) -> u16 {
    raw.and_then(|p| p.trim().parse::<u16>().ok())
        .filter(|p| *p != 0)
        .unwrap_or(DEFAULT_PORT)
}

/// The app-source resolution order, explicit flag strongest: `--app`, then
/// `$AMT_WEB_APP` (both error loudly downstream if bad — explicit config must
/// never fall through silently), then a checkout found by walking up (so
/// dogfooders see local edits), and finally the embedded copy extracted to the
/// data dir — the packaged-install path that makes `brew install amt` a
/// complete board setup. Separated from `resolve` so the ordering is testable
/// without bun on PATH.
fn resolve_app(
    app_override: Option<&Path>,
    env_app: Option<PathBuf>,
    cwd: &Path,
    data_dir: &Path,
) -> Result<PathBuf> {
    if let Some(p) = app_override {
        return Ok(p.to_path_buf());
    }
    if let Some(p) = env_app {
        return Ok(p);
    }
    if let Some(p) = find_web_app(cwd) {
        return Ok(p);
    }
    extract_embedded_web_app(data_dir)
}

/// Walk up from `start` looking for `apps/web/server.ts`.
fn find_web_app(start: &Path) -> Option<PathBuf> {
    let mut dir = Some(start.to_path_buf());
    while let Some(d) = dir {
        let candidate = d.join("apps").join("web").join("server.ts");
        if candidate.is_file() {
            return Some(candidate);
        }
        dir = d.parent().map(Path::to_path_buf);
    }
    None
}

// ------------------------------------------------------------ embedded app

/// The web app's source files, compiled into the binary (AMT-26) so released
/// `amt` serves the board without a checkout. The app is deliberately tiny
/// (~124 KB, vanilla TS, zero npm dependencies — verified to serve from a bare
/// copy of exactly these files), which is what makes include_str! reasonable.
const EMBEDDED_WEB_APP: &[(&str, &str)] = &[
    ("server.ts", include_str!("../../../apps/web/server.ts")),
    ("guard.ts", include_str!("../../../apps/web/guard.ts")),
    ("search.ts", include_str!("../../../apps/web/search.ts")),
    ("index.html", include_str!("../../../apps/web/index.html")),
    (
        "package.json",
        include_str!("../../../apps/web/package.json"),
    ),
    ("src/ui.ts", include_str!("../../../apps/web/src/ui.ts")),
    (
        "src/views.ts",
        include_str!("../../../apps/web/src/views.ts"),
    ),
    (
        "src/board.ts",
        include_str!("../../../apps/web/src/board.ts"),
    ),
    (
        "src/review.ts",
        include_str!("../../../apps/web/src/review.ts"),
    ),
    ("src/app.ts", include_str!("../../../apps/web/src/app.ts")),
    ("src/time.ts", include_str!("../../../apps/web/src/time.ts")),
    (
        "src/labels.ts",
        include_str!("../../../apps/web/src/labels.ts"),
    ),
    (
        "src/drafts.ts",
        include_str!("../../../apps/web/src/drafts.ts"),
    ),
    (
        "src/style.css",
        include_str!("../../../apps/web/src/style.css"),
    ),
];

/// Per-user data dir for the extracted app. ONE stable, unversioned path, on
/// purpose: service units bake this path into ExecStart, so a versioned dir
/// would leave every installed service pointing at the old version after an
/// upgrade — permanently stale, or crash-looping if the dir were cleaned.
/// Freshness comes from extraction instead: every serve-path command converges
/// the dir to the running binary's embedded content, and a running service
/// picks up refreshed frontend files on its next request (Bun re-bundles from
/// disk per request in dev serving). Outside ~/Documents by construction, so
/// on macOS the login service reads it without any TCC grant — packaged users
/// skip the trap that checkout users can hit.
pub fn web_data_dir() -> Result<PathBuf> {
    let home = home_dir()?;
    let base = if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else if cfg!(target_os = "windows") {
        local_app_data(&home)
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local").join("share"))
    };
    Ok(base.join("ametrite").join("web").join("current"))
}

/// Write the embedded app under `dir`, overwriting so the extracted copy
/// always matches this binary. Returns the path to `server.ts`.
pub fn extract_embedded_web_app(dir: &Path) -> Result<PathBuf> {
    for (rel, content) in EMBEDDED_WEB_APP {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Skip the write when identical: a running service's Bun re-bundles
        // from disk per request, so gratuitous rewrites would churn it (and a
        // source-built and released binary sharing this dir would flip-flop).
        let unchanged = std::fs::read_to_string(&path)
            .map(|c| c == *content)
            .unwrap_or(false);
        if !unchanged {
            // Write-then-rename so a service racing this extraction can never
            // read a torn file (fs::write is not atomic; rename in-dir is).
            let tmp = path.with_extension("tmp-extract");
            std::fs::write(&tmp, content)?;
            std::fs::rename(&tmp, &path)?;
        }
    }
    Ok(dir.join("server.ts"))
}

/// Locate `bun`: PATH first, then where Bun's own installer puts it, since a
/// fresh install may not be on this shell's PATH yet (and a service or agent
/// shell often has a minimal one). Order: PATH, `$BUN_INSTALL/bin`,
/// `~/.bun/bin`.
fn find_bun() -> Result<PathBuf> {
    let windows = cfg!(windows);
    let pathext = std::env::var("PATHEXT").ok();
    let bun_install = std::env::var_os("BUN_INSTALL")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let home = home_dir().ok();
    find_bun_in(
        std::env::var_os("PATH").as_deref(),
        windows,
        pathext.as_deref(),
        bun_install.as_deref(),
        home.as_deref(),
    )
}

/// [`find_bun`] with every input explicit, so the probe order is testable.
fn find_bun_in(
    path: Option<&std::ffi::OsStr>,
    windows: bool,
    pathext: Option<&str>,
    bun_install: Option<&Path>,
    home: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(found) = path.and_then(|p| which_in("bun", p, windows, pathext)) {
        return Ok(found);
    }
    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    if let Some(b) = bun_install {
        dirs.push(("$BUN_INSTALL/bin".into(), b.join("bin")));
    }
    if let Some(h) = home {
        dirs.push(("~/.bun/bin".into(), h.join(".bun").join("bin")));
    }
    let names = exe_names("bun", windows, pathext);
    for (_, dir) in &dirs {
        if let Some(found) = names.iter().map(|n| dir.join(n)).find(|p| p.is_file()) {
            return Ok(found);
        }
    }
    let mut searched = vec!["PATH".to_string()];
    searched.extend(
        dirs.iter()
            .map(|(label, dir)| format!("{label} ({})", dir.display())),
    );
    if bun_install.is_none() {
        searched.push("$BUN_INSTALL/bin (BUN_INSTALL is not set)".into());
    }
    if home.is_none() {
        searched.push("~/.bun/bin (no home directory)".into());
    }
    Err(msg(format!(
        "`bun` not found (searched: {}). The web board is a Bun app (see https://bun.sh); \
         install it, or pass --bun <path>",
        searched.join(", ")
    )))
}

/// First match for `name` in the PATH-style list `path`, with the platform
/// explicit so it is testable.
fn which_in(
    name: &str,
    path: &std::ffi::OsStr,
    windows: bool,
    pathext: Option<&str>,
) -> Option<PathBuf> {
    let names = exe_names(name, windows, pathext);
    std::env::split_paths(path)
        .flat_map(|d| names.iter().map(move |n| d.join(n)))
        .find(|p| p.is_file())
}

/// The file names `which` tries in each PATH directory. Pure. On Windows a
/// command is found by appending each `PATHEXT` extension, in order (AMT-55:
/// a bare `bun` never matched `bun.exe`, and npm's extensionless `bun` is a
/// sh script cmd can't run). Only the extensions `Command` can start are
/// kept: PATHEXT also lists `.JS`, `.VBS`, and often `.PS1`, and npm writes a
/// `bun.ps1`, which would fail with "not a valid Win32 application".
pub fn exe_names(name: &str, windows: bool, pathext: Option<&str>) -> Vec<String> {
    if !windows {
        return vec![name.to_string()];
    }
    pathext
        .filter(|p| !p.trim().is_empty())
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), ".com" | ".exe" | ".bat" | ".cmd"))
        .map(|e| format!("{name}{e}"))
        .collect()
}

/// PATH for the server process, with the directories holding `amt` and `bun`
/// prepended. The board shells out to `amt` for every mutation, and a service
/// manager starts jobs with a minimal PATH — without this the board renders
/// fine but silently can't write. (Learned the hard way installing this by
/// hand.) Pure so the ordering is testable.
pub fn child_path(exe_dir: Option<&Path>, bun_dir: Option<&Path>, current: &str) -> String {
    child_path_on(exe_dir, bun_dir, current, cfg!(windows))
}

/// [`child_path`] with the platform explicit: PATH is `;`-separated on
/// Windows, where `C:\…` makes `:` part of every entry (AMT-55).
fn child_path_on(
    exe_dir: Option<&Path>,
    bun_dir: Option<&Path>,
    current: &str,
    windows: bool,
) -> String {
    let sep = if windows { ';' } else { ':' };
    let mut parts: Vec<String> = Vec::new();
    for d in [exe_dir, bun_dir].into_iter().flatten() {
        let s = d.to_string_lossy().into_owned();
        if !s.is_empty() && !parts.contains(&s) {
            parts.push(s);
        }
    }
    for p in current.split(sep).filter(|p| !p.is_empty()) {
        if !parts.contains(&p.to_string()) {
            parts.push(p.to_string());
        }
    }
    parts.join(&sep.to_string())
}

/// The directory three levels above `server.ts` — the repo root for a
/// checkout. The server itself resolves its files via `import.meta.dir`, so
/// for the extracted layout (where this lands on `~/…/ametrite`) the cwd is
/// inert; it exists so a checkout's `node_modules`, if one ever appears,
/// resolves correctly.
pub fn project_root(app: &Path) -> PathBuf {
    app.parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .map(crate::paths::simplified)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// macOS only: warn when the web app lives somewhere a login service can't
/// read without a TCC grant the user must approve interactively. Hit for real
/// during development — the service starts, then blocks on its first read with
/// no error anywhere.
fn warn_if_tcc_protected(app: &Path) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let home = match home_dir() {
        Ok(h) => h,
        Err(_) => return,
    };
    for guarded in ["Documents", "Desktop", "Downloads"] {
        if app.starts_with(home.join(guarded)) {
            eprintln!(
                "warning: the web app is under ~/{guarded}, which macOS protects. \
                 If the board never comes up, approve the access prompt, or move the \
                 checkout outside ~/{guarded} and re-run `amt serve --install`."
            );
            return;
        }
    }
}

/// Build the command that runs the board.
fn server_command(cfg: &ServeConfig) -> Command {
    let mut cmd = Command::new(&cfg.bun);
    cmd.arg("run").arg(&cfg.app);
    cmd.current_dir(project_root(&cfg.app));
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let bun_dir = cfg.bun.parent().map(Path::to_path_buf);
    let current = std::env::var("PATH").unwrap_or_default();
    cmd.env(
        "PATH",
        child_path(exe_dir.as_deref(), bun_dir.as_deref(), &current),
    );
    cmd.env("AMT_PORT", cfg.port.to_string());
    cmd
}

/// Run the board in the foreground. On Unix this REPLACES the current process
/// (see the module docs), so it never returns on success.
pub fn run(cfg: &ServeConfig) -> Result<()> {
    let mut cmd = server_command(cfg);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // exec() only returns on failure.
        let err = cmd.exec();
        Err(msg(format!("failed to exec {}: {err}", cfg.bun.display())))
    }
    #[cfg(not(unix))]
    {
        let status = cmd
            .status()
            .map_err(|e| msg(format!("failed to run {}: {e}", cfg.bun.display())))?;
        if !status.success() {
            return Err(msg(format!("web server exited with {status}")));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- unit files

/// Where this platform's unit file lives.
pub fn unit_path() -> Result<PathBuf> {
    let home = home_dir()?;
    Ok(if cfg!(target_os = "macos") {
        home.join("Library")
            .join("LaunchAgents")
            .join(format!("{MACOS_LABEL}.plist"))
    } else if cfg!(target_os = "windows") {
        // The launcher the Scheduled Task runs (AMT-41); see schtasks_create_args.
        local_app_data(&home).join("ametrite").join("board.cmd")
    } else {
        home.join(".config")
            .join("systemd")
            .join("user")
            .join(LINUX_UNIT)
    })
}

/// Where the service's stdout/stderr land (systemd uses the journal instead).
pub fn log_path() -> Result<PathBuf> {
    let home = home_dir()?;
    Ok(if cfg!(target_os = "macos") {
        home.join("Library")
            .join("Logs")
            .join("ametrite")
            .join("web.log")
    } else {
        home.join(".local")
            .join("state")
            .join("ametrite")
            .join("web.log")
    })
}

/// `%LOCALAPPDATA%`, or its default location under the profile.
fn local_app_data(home: &Path) -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("AppData").join("Local"))
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| msg("cannot locate home directory (HOME/USERPROFILE unset)"))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// macOS LaunchAgent. Pure so the exact file is testable.
///
/// Runs bun directly (see the module docs on TCC) with everything resolved at
/// install time: the app path, because a service has no useful cwd; and PATH,
/// because a service starts with a minimal one and the board shells out to
/// `amt` for every mutation — without it the board renders but can't write.
pub fn render_plist(
    bun: &Path,
    app: &Path,
    cwd: &Path,
    path_env: &str,
    log: &Path,
    port: u16,
) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <!-- `amt serve` resolves bun, the web app, and PATH at run time, so this
       unit never needs editing when the checkout moves or bun is upgraded. -->
  <key>ProgramArguments</key>
  <array>
    <string>{bun}</string>
    <string>run</string>
    <string>{app}</string>
  </array>
  <key>WorkingDirectory</key><string>{cwd}</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>AMT_PORT</key><string>{port}</string>
    <key>PATH</key><string>{path_env}</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        label = MACOS_LABEL,
        bun = xml_escape(&bun.to_string_lossy()),
        app = xml_escape(&app.to_string_lossy()),
        cwd = xml_escape(&cwd.to_string_lossy()),
        path_env = xml_escape(path_env),
        log = xml_escape(&log.to_string_lossy()),
        port = port,
    )
}

/// systemd user unit. Pure so the exact file is testable. The resolved
/// web-app path is baked in for the same reason as the plist.
pub fn render_systemd_unit(
    bun: &Path,
    app: &Path,
    cwd: &Path,
    path_env: &str,
    port: u16,
) -> String {
    format!(
        "[Unit]\n\
         Description=Ametrite web board\n\
         After=default.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         Environment=AMT_PORT={port}\n\
         Environment=PATH={path_env}\n\
         WorkingDirectory={cwd}\n\
         ExecStart={bun} run {app}\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        bun = bun.display(),
        app = app.display(),
        cwd = cwd.display(),
        path_env = path_env,
        port = port,
    )
}

/// `schtasks /Create` refuses a `/TR` longer than this many characters.
const SCHTASKS_TR_MAX: usize = 261;

/// The batch file the Windows logon task runs. Pure so the exact file is
/// testable. Like the plist and the systemd unit, it carries everything
/// resolved at install time, including the port (AMT-41: the task used to
/// take `AMT_PORT` from the logon environment, not the one `--install` saw)
/// and the `amt` the board shells out to for every write. That one goes in as
/// `AMT_BIN`, which `server.ts` checks first, rather than as a PATH edit:
/// expanding `%PATH%` inside a batch line breaks on entries with quotes
/// (AMT-55).
/// The task runs this file instead of an inline `cmd /c` line because
/// `schtasks` caps `/TR` at 261 characters, which the four paths plus the
/// port setting can exceed for a long user name.
///
/// `chcp 65001` comes first so cmd reads the remaining lines (written as
/// UTF-8) correctly when a path has non-ASCII characters. `%` is doubled
/// because cmd expands `%…%` even inside quotes; with delayed expansion off,
/// nothing else in a path is special within quotes.
pub fn render_windows_launcher(
    amt: &Path,
    bun: &Path,
    app: &Path,
    cwd: &Path,
    log: &Path,
    port: u16,
) -> String {
    // cmd rejects `\\?\` verbatim paths as a current directory ("CMD does not
    // support UNC paths as current directories"), so every path in the file is
    // written in its plain form.
    let q = |p: &Path| {
        crate::paths::simplified(p)
            .display()
            .to_string()
            .replace('%', "%%")
    };
    [
        "@echo off".to_string(),
        "rem Ametrite web board, started at logon by the \"Ametrite Web\" task.".to_string(),
        "rem Written by `amt serve --install`; re-run that instead of editing.".to_string(),
        // A registry default can turn delayed expansion on, which would eat
        // `!` in a path; this file never wants it.
        "setlocal DisableDelayedExpansion".to_string(),
        "chcp 65001 >nul".to_string(),
        format!("cd /d \"{}\" || exit /b 1", q(cwd)),
        format!("set \"AMT_PORT={port}\""),
        format!("set \"AMT_BIN={}\"", q(amt)),
        format!("\"{}\" run \"{}\" >> \"{}\" 2>&1", q(bun), q(app), q(log)),
        String::new(),
    ]
    .join("\r\n")
}

/// The port a launcher written by [`render_windows_launcher`] serves on, so
/// reinstall and uninstall stop the board that is actually running rather
/// than whatever `AMT_PORT` the current shell has.
pub fn launcher_port(launcher: &str) -> Option<u16> {
    launcher.lines().find_map(|l| {
        l.trim()
            .strip_prefix("set \"AMT_PORT=")?
            .strip_suffix('"')?
            .parse()
            .ok()
            .filter(|p| *p != 0)
    })
}

/// The ports a Windows reinstall must stop a board on: the one the installed
/// launcher records (or, when a task from before launchers exists, the
/// default it most likely ran on), plus the port being installed, which the
/// new board must be able to bind. With no task at all, the default port is
/// not stopped unless it is the one being installed. Pure; `task_exists` is
/// only consulted when no launcher recorded a port.
pub fn ports_to_stop(
    installed: Option<u16>,
    task_exists: impl FnOnce() -> bool,
    installing: u16,
) -> Vec<u16> {
    let old = installed.or_else(|| task_exists().then_some(DEFAULT_PORT));
    let mut ports: Vec<u16> = old.into_iter().chain([installing]).collect();
    ports.dedup();
    ports
}

/// Whether the board's Scheduled Task is registered.
fn windows_task_exists() -> bool {
    Command::new("schtasks")
        .args(["/Query", "/TN", WINDOWS_TASK])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// The port of the installed Windows launcher, if there is one.
fn installed_launcher_port() -> Option<u16> {
    launcher_port(&std::fs::read_to_string(unit_path().ok()?).ok()?)
}

/// The `schtasks` argv that registers the Windows logon task. Pure/testable.
/// A user-level Scheduled Task, deliberately not a Windows Service: a service
/// needs administrator rights, which is far too much for a local dashboard.
pub fn schtasks_create_args(launcher: &Path) -> Result<Vec<String>> {
    let tr = format!("\"{}\"", launcher.display());
    // schtasks counts UTF-16 units, so a character outside the BMP is two.
    let len = tr.encode_utf16().count();
    if len > SCHTASKS_TR_MAX {
        return Err(msg(format!(
            "the board launcher path is too long for a Scheduled Task \
             ({len} characters; schtasks /TR allows {SCHTASKS_TR_MAX}): {tr}"
        )));
    }
    Ok(vec![
        "/Create".into(),
        "/F".into(), // replace an existing task — makes install idempotent
        "/SC".into(),
        "ONLOGON".into(),
        "/TN".into(),
        WINDOWS_TASK.into(),
        "/TR".into(),
        tr,
    ])
}

// ------------------------------------------------------------- install/status

fn run_tool(program: &str, args: &[String]) -> Result<()> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| msg(format!("failed to run {program}: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(msg(format!(
            "{program} {} failed: {}",
            args.join(" "),
            err.trim()
        )));
    }
    Ok(())
}

/// One service-manager invocation. `required` steps abort on failure;
/// best-effort ones (stopping something that may not be running) don't.
pub struct Step {
    pub args: Vec<String>,
    pub required: bool,
}

impl Step {
    fn run(&self, program: &str) -> Result<()> {
        match run_tool(program, &self.args) {
            Err(e) if self.required => Err(e),
            _ => Ok(()),
        }
    }
}

fn step(required: bool, args: &[&str]) -> Step {
    Step {
        args: args.iter().map(|a| a.to_string()).collect(),
        required,
    }
}

/// systemd: `enable --now` leaves an already-active unit running the OLD
/// code, so an upgrade followed by `serve --install` kept serving the
/// previous server.ts (AMT-40). `restart` starts it if stopped and restarts
/// it if running; `reset-failed` first, so a unit that tripped its start
/// limit in a crash loop accepts the restart. Pure so the sequence is testable.
pub fn systemd_install_steps() -> Vec<Step> {
    vec![
        step(true, &["--user", "daemon-reload"]),
        step(true, &["--user", "enable", LINUX_UNIT]),
        step(false, &["--user", "reset-failed", LINUX_UNIT]),
        step(true, &["--user", "restart", LINUX_UNIT]),
    ]
}

/// Task Scheduler: `/Create /F` replaces the task definition, then `/Run`
/// starts it. Stopping the running instance happens before these, in
/// [`windows_stop_board`] (AMT-40).
pub fn windows_install_steps(create: Vec<String>) -> [Step; 2] {
    [
        Step {
            args: create,
            required: true,
        },
        step(false, &["/Run", "/TN", WINDOWS_TASK]),
    ]
}

/// Removing the task; best effort, so uninstall succeeds when nothing was
/// installed. Stopping the running board happens first, in
/// [`windows_stop_board`].
pub fn windows_uninstall_step() -> Step {
    step(false, &["/Delete", "/F", "/TN", WINDOWS_TASK])
}

/// Stop a running Windows board so it can be replaced or removed (AMT-40).
/// `schtasks /End` terminates the task's action process, which is the
/// `cmd /c` wrapper; Task Scheduler does not reliably take its child with
/// it, so `bun.exe` can survive holding the port. So also find whoever
/// listens on the board's port and, only if it is bun, kill its tree.
/// Everything is best effort: nothing running is not an error.
fn windows_stop_board(port: u16) {
    let _ = step(false, &["/End", "/TN", WINDOWS_TASK]).run("schtasks");
    // Every protocol, not `-p TCP`: that lists IPv4 only, and a pre-0.3.0
    // board listens dual-stack on `[::]` — the one most worth stopping
    // (AMT-42). Several boards can share the port across families.
    let pids = tool_stdout("netstat", &["-ano"])
        .map(|o| netstat_listeners(&o, port))
        .unwrap_or_default();
    for pid in pids {
        let filter = format!("PID eq {pid}");
        let image = tool_stdout("tasklist", &["/FI", &filter, "/FO", "CSV", "/NH"])
            .and_then(|o| tasklist_image(&o));
        if image.is_some_and(|i| i.eq_ignore_ascii_case("bun.exe")) {
            let pid = pid.to_string();
            let _ = run_tool("taskkill", &["/F".into(), "/T".into(), "/PID".into(), pid]);
        }
    }
}

/// A tool's stdout, or None if it could not run or failed.
fn tool_stdout(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Every PID listening on `port` — IPv4 or IPv6, loopback or any address —
/// in `netstat -ano` output. TCP rows are `Proto Local Foreign State PID`
/// (UDP rows have no State, so they never match); the State column is
/// localized, so a listener is recognized by its unspecified foreign address.
pub fn netstat_listeners(out: &str, port: u16) -> Vec<u32> {
    let mut pids: Vec<u32> = out
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let [proto, local, foreign, _state, pid] = f.as_slice() else {
                return None;
            };
            let (host, p) = local.rsplit_once(':')?;
            let listening = proto.eq_ignore_ascii_case("TCP")
                && (*foreign == "0.0.0.0:0" || *foreign == "[::]:0")
                && matches!(host, "127.0.0.1" | "0.0.0.0" | "[::1]" | "[::]")
                && p.parse::<u16>().ok() == Some(port);
            if listening {
                pid.parse().ok()
            } else {
                None
            }
        })
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// The image name from `tasklist /FO CSV /NH` output (`"bun.exe","1234",…`),
/// or None when no task matched (tasklist then prints a localized notice).
pub fn tasklist_image(out: &str) -> Option<String> {
    let line = out.lines().find(|l| l.starts_with('"'))?;
    let rest = &line[1..];
    Some(rest[..rest.find('"')?].to_string())
}

/// Install (or refresh) the login service and start it — restarting it if it
/// was already running, so it serves the current code. Idempotent.
pub fn install(cfg: &ServeConfig) -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let log = log_path()?;
    // Resolve now what the service can't resolve later: the project root (a
    // service has no useful cwd) and a PATH that can find `amt` and `bun`.
    let cwd = project_root(&cfg.app);
    let path_env = child_path(
        exe.parent(),
        cfg.bun.parent(),
        &std::env::var("PATH").unwrap_or_default(),
    );
    if let Some(d) = log.parent() {
        std::fs::create_dir_all(d)?;
    }
    if cfg!(target_os = "windows") {
        let launcher = unit_path()?;
        let create = schtasks_create_args(&launcher)?;
        // Stop the old board before re-registering: `/End` alone may leave
        // bun running (see windows_stop_board), and the new task's bun could
        // not bind the port it still holds. If anything below then fails, the
        // board stays stopped — the error says so.
        let previous = std::fs::read(&launcher).ok();
        let old_port = previous
            .as_deref()
            .and_then(|b| launcher_port(&String::from_utf8_lossy(b)));
        for port in ports_to_stop(old_port, windows_task_exists, cfg.port) {
            windows_stop_board(port);
        }
        let stopped = |e: crate::error::Error| {
            msg(format!(
                "{e} (the previous board was stopped; rerun `amt serve --install`)"
            ))
        };
        if let Some(d) = launcher.parent() {
            std::fs::create_dir_all(d).map_err(|e| stopped(e.into()))?;
        }
        std::fs::write(
            &launcher,
            render_windows_launcher(&exe, &cfg.bun, &cfg.app, &cwd, &log, cfg.port),
        )
        .map_err(|e| stopped(e.into()))?;
        let [create, run] = windows_install_steps(create);
        if let Err(e) = create.run("schtasks") {
            // Leave the launcher as it was, so --status, --uninstall, and the
            // upgrade hint don't describe a board that was never registered.
            let _ = match &previous {
                Some(bytes) => std::fs::write(&launcher, bytes),
                None => std::fs::remove_file(&launcher),
            };
            return Err(stopped(e));
        }
        run.run("schtasks")?;
        // `schtasks /Run` only queues the task; a launcher that dies at once
        // (a bad path, a missing bun) would otherwise "install" cleanly.
        if !wait_for_port(cfg.port, std::time::Duration::from_secs(10)) {
            return Err(msg(format!(
                "the board task was registered and started, but nothing answered on port {} \
                 within 10s; see the log at {} and the launcher at {}",
                cfg.port,
                log.display(),
                launcher.display()
            )));
        }
        return Ok(launcher);
    }
    let unit = unit_path()?;
    if let Some(d) = unit.parent() {
        std::fs::create_dir_all(d)?;
    }
    if cfg!(target_os = "macos") {
        std::fs::write(
            &unit,
            render_plist(&cfg.bun, &cfg.app, &cwd, &path_env, &log, cfg.port),
        )?;
        warn_if_tcc_protected(&cfg.app);
        let target = format!("gui/{}", uid());
        // Unload first so a re-install picks up the new file rather than
        // erroring with "service already loaded".
        let _ = run_tool(
            "launchctl",
            &["bootout".into(), format!("{target}/{MACOS_LABEL}")],
        );
        // bootout is asynchronous: bootstrapping while the old job is still
        // tearing down fails with "Input/output error". Retry briefly.
        let args = [
            "bootstrap".to_string(),
            target,
            unit.to_string_lossy().into_owned(),
        ];
        let mut last = Ok(());
        for attempt in 0..6 {
            last = run_tool("launchctl", &args);
            if last.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250 * (attempt + 1)));
        }
        last?;
    } else {
        std::fs::write(
            &unit,
            render_systemd_unit(&cfg.bun, &cfg.app, &cwd, &path_env, cfg.port),
        )?;
        for step in systemd_install_steps() {
            step.run("systemctl")?;
        }
    }
    Ok(unit)
}

/// Remove the service, leaving no trace. Succeeds even if nothing was installed.
pub fn uninstall() -> Result<()> {
    if cfg!(target_os = "windows") {
        windows_stop_board(installed_launcher_port().unwrap_or_else(port_from_env));
        windows_uninstall_step().run("schtasks")?;
        if let Ok(launcher) = unit_path() {
            if launcher.exists() {
                std::fs::remove_file(&launcher)?;
            }
        }
        return Ok(());
    }
    if cfg!(target_os = "macos") {
        let _ = run_tool(
            "launchctl",
            &["bootout".into(), format!("gui/{}/{MACOS_LABEL}", uid())],
        );
    } else {
        let _ = run_tool(
            "systemctl",
            &[
                "--user".into(),
                "disable".into(),
                "--now".into(),
                LINUX_UNIT.into(),
            ],
        );
        let _ = run_tool("systemctl", &["--user".into(), "daemon-reload".into()]);
    }
    if let Ok(unit) = unit_path() {
        if unit.exists() {
            std::fs::remove_file(&unit)?;
        }
    }
    Ok(())
}

fn uid() -> String {
    // `id -u` avoids a libc dependency for the one number launchctl needs.
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// What `serve --status` reports.
#[derive(Debug)]
pub struct ServeStatus {
    /// A unit/task file is installed.
    pub installed: bool,
    /// The board is actually answering on its port — the fact a human cares
    /// about, and independent of what the service manager believes.
    pub responding: bool,
    pub port: u16,
    pub unit: Option<PathBuf>,
    pub log: Option<PathBuf>,
}

pub fn status() -> Result<ServeStatus> {
    // On Windows the launcher records the port the board was installed with.
    let port = if cfg!(target_os = "windows") {
        installed_launcher_port().unwrap_or_else(port_from_env)
    } else {
        port_from_env()
    };
    let unit = unit_path().ok();
    let installed = if cfg!(target_os = "windows") {
        windows_task_exists()
    } else {
        unit.as_ref().is_some_and(|u| u.exists())
    };
    Ok(ServeStatus {
        installed,
        responding: port_responds(port),
        port,
        // An install from before launchers (AMT-41) has a task but no file.
        unit: unit.filter(|u| installed && u.exists()),
        log: log_path().ok(),
    })
}

/// Poll until something accepts connections on `port`, up to `timeout`.
fn wait_for_port(port: u16, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if port_responds(port) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// True if something accepts a TCP connection on the board's port.
fn port_responds(port: u16) -> bool {
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(400)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_path_puts_amt_and_bun_first() {
        // The board shells out to `amt`; a service manager's bare PATH would
        // otherwise leave it readable but unable to write.
        let p = child_path_on(
            Some(Path::new("/opt/amt/bin")),
            Some(Path::new("/home/u/.bun/bin")),
            "/usr/bin:/bin",
            false,
        );
        assert_eq!(p, "/opt/amt/bin:/home/u/.bun/bin:/usr/bin:/bin");
    }

    #[test]
    fn child_path_does_not_duplicate_entries() {
        let p = child_path_on(
            Some(Path::new("/usr/bin")),
            Some(Path::new("/usr/bin")),
            "/usr/bin:/bin",
            false,
        );
        assert_eq!(p, "/usr/bin:/bin");
    }

    #[test]
    fn child_path_uses_semicolons_on_windows() {
        let p = child_path_on(
            Some(Path::new(r"C:\Users\a\.cargo\bin")),
            Some(Path::new(r"C:\Users\a\.bun\bin")),
            r"C:\Windows\system32;C:\Windows;;C:\Users\a\.cargo\bin",
            true,
        );
        assert_eq!(
            p,
            r"C:\Users\a\.cargo\bin;C:\Users\a\.bun\bin;C:\Windows\system32;C:\Windows"
        );
    }

    #[test]
    fn exe_names_follow_pathext_on_windows() {
        assert_eq!(exe_names("bun", false, Some(".EXE")), vec!["bun"]);
        assert_eq!(
            exe_names("bun", true, None),
            vec!["bun.com", "bun.exe", "bun.bat", "bun.cmd"]
        );
        assert_eq!(
            exe_names("bun", true, Some(".PS1;.EXE;.CMD;;.JS ; junk;.VBS")),
            vec!["bun.exe", "bun.cmd"],
            "order kept; only what Command can start"
        );
        assert_eq!(
            exe_names("bun", true, Some("  ")).len(),
            4,
            "blank = default"
        );
        // Never the bare name on Windows: npm's extensionless `bun` is a sh script.
        assert!(!exe_names("bun", true, None).contains(&"bun".to_string()));
    }

    #[test]
    fn which_finds_bun_exe_but_not_a_bare_shim_on_windows() {
        let shims = tempfile::tempdir().unwrap();
        let bins = tempfile::tempdir().unwrap();
        // npm's extensionless sh script comes first on PATH; cmd can't run it.
        std::fs::write(shims.path().join("bun"), b"#!/bin/sh").unwrap();
        std::fs::write(bins.path().join("bun.exe"), b"").unwrap();
        let path = std::env::join_paths([shims.path(), bins.path()]).unwrap();
        assert_eq!(
            which_in("bun", &path, true, Some(".COM;.EXE;.BAT;.CMD")),
            Some(bins.path().join("bun.exe"))
        );
        // Elsewhere the bare name is the command.
        assert_eq!(
            which_in("bun", &path, false, None),
            Some(shims.path().join("bun"))
        );
        assert_eq!(which_in("nope", &path, true, None), None);
    }

    #[test]
    fn child_path_survives_an_empty_environment() {
        let p = child_path_on(Some(Path::new("/opt/amt/bin")), None, "", false);
        assert_eq!(p, "/opt/amt/bin");
        assert_eq!(child_path_on(None, None, "/bin", false), "/bin");
    }

    #[test]
    fn plist_runs_amt_serve_and_keeps_it_alive() {
        let x = render_plist(
            Path::new("/home/u/.bun/bin/bun"),
            Path::new("/repo/apps/web/server.ts"),
            Path::new("/repo"),
            "/opt/amt/bin:/usr/bin",
            Path::new("/tmp/web.log"),
            1776,
        );
        // Runs bun directly — routing through `amt` costs bun its TCC identity
        // on macOS (see the module docs).
        assert!(x.contains("<string>/home/u/.bun/bin/bun</string>"));
        assert!(x.contains("<string>run</string>"));
        assert!(x.contains("/repo/apps/web/server.ts"));
        // Everything a service can't work out for itself is recorded.
        assert!(x.contains("<key>WorkingDirectory</key><string>/repo</string>"));
        assert!(x.contains("<key>PATH</key><string>/opt/amt/bin:/usr/bin</string>"));
        // Restart-on-crash and start-at-login come from launchd, not from a
        // supervisor loop of ours.
        assert!(x.contains("<key>KeepAlive</key><true/>"));
        assert!(x.contains("<key>RunAtLoad</key><true/>"));
        assert!(x.contains("<key>AMT_PORT</key><string>1776</string>"));
        assert!(x.contains("/tmp/web.log"));
        assert!(x.contains(MACOS_LABEL));
    }

    #[test]
    fn plist_escapes_xml_in_paths() {
        // A checkout under a directory with an ampersand must not produce a
        // malformed plist that launchd silently refuses.
        let x = render_plist(
            Path::new("/Users/a/R&D/bun"),
            Path::new("/Users/a/R&D/apps/web/server.ts"),
            Path::new("/Users/a/R&D"),
            "/usr/bin",
            Path::new("/tmp/l.log"),
            1776,
        );
        assert!(x.contains("/Users/a/R&amp;D/bun"));
        assert!(x.contains("/Users/a/R&amp;D/apps/web/server.ts"));
        assert!(
            !x.contains("R&D"),
            "a raw & would make launchd reject the plist"
        );
    }

    #[test]
    fn systemd_unit_restarts_and_starts_at_login() {
        let u = render_systemd_unit(
            Path::new("/usr/local/bin/bun"),
            Path::new("/repo/apps/web/server.ts"),
            Path::new("/repo"),
            "/opt/amt/bin:/usr/bin",
            1776,
        );
        assert!(u.contains("ExecStart=/usr/local/bin/bun run /repo/apps/web/server.ts"));
        assert!(u.contains("WorkingDirectory=/repo"));
        assert!(u.contains("Environment=PATH=/opt/amt/bin:/usr/bin"));
        assert!(u.contains("Restart=on-failure"));
        assert!(u.contains("WantedBy=default.target"));
        assert!(u.contains("Environment=AMT_PORT=1776"));
    }

    #[test]
    fn port_override_flows_into_every_unit() {
        assert!(render_plist(
            Path::new("/bun"),
            Path::new("/app.ts"),
            Path::new("/r"),
            "/p",
            Path::new("/b"),
            4242
        )
        .contains("<string>4242</string>"));
        assert!(render_systemd_unit(
            Path::new("/bun"),
            Path::new("/app.ts"),
            Path::new("/r"),
            "/p",
            4242
        )
        .contains("AMT_PORT=4242"));
        // AMT-41: Windows used to drop it and take the logon environment's.
        assert!(render_windows_launcher(
            Path::new("C:\\amt.exe"),
            Path::new("C:\\bun.exe"),
            Path::new("C:\\app.ts"),
            Path::new("C:\\r"),
            Path::new("C:\\b"),
            4242
        )
        .contains("set \"AMT_PORT=4242\""));
    }

    fn argv(steps: &[Step]) -> Vec<String> {
        steps.iter().map(|s| s.args.join(" ")).collect()
    }

    /// AMT-40: re-installing must restart a running board, or an upgrade
    /// keeps serving the old server.ts.
    #[test]
    fn systemd_install_restarts_a_running_unit() {
        let steps = systemd_install_steps();
        let cmds = argv(&steps);
        assert_eq!(
            cmds,
            vec![
                "--user daemon-reload".to_string(),
                format!("--user enable {LINUX_UNIT}"),
                format!("--user reset-failed {LINUX_UNIT}"),
                format!("--user restart {LINUX_UNIT}"),
            ]
        );
        assert!(
            !cmds.iter().any(|c| c.contains("--now")),
            "enable --now never restarts"
        );
        // Only reset-failed is best effort (nothing to reset is fine).
        let required: Vec<bool> = steps.iter().map(|s| s.required).collect();
        assert_eq!(required, vec![true, true, false, true]);
    }

    #[test]
    fn windows_install_recreates_then_runs_the_task() {
        let steps = windows_install_steps(vec!["/Create".into(), "/F".into()]);
        assert_eq!(
            argv(&steps),
            vec!["/Create /F".to_string(), format!("/Run /TN {WINDOWS_TASK}")]
        );
        // Failing to create the task is an error; /Run racing a logon start isn't.
        assert!(steps[0].required && !steps[1].required);
    }

    #[test]
    fn windows_uninstall_is_best_effort() {
        let s = windows_uninstall_step();
        assert_eq!(s.args.join(" "), format!("/Delete /F /TN {WINDOWS_TASK}"));
        assert!(
            !s.required,
            "uninstall must succeed when nothing is installed"
        );
    }

    #[test]
    fn port_parse_agrees_with_the_board() {
        assert_eq!(parse_port(None), DEFAULT_PORT);
        assert_eq!(parse_port(Some("4242")), 4242);
        assert_eq!(parse_port(Some(" 5000\n")), 5000);
        for bad in ["", "0", "70000", "-1", "abc"] {
            assert_eq!(parse_port(Some(bad)), DEFAULT_PORT, "{bad:?}");
        }
    }

    #[test]
    fn netstat_finds_every_listener_on_the_port_in_both_families() {
        let out = "\r\nActive Connections\r\n\r\n  Proto  Local Address          Foreign Address        State           PID\r\n\
  TCP    0.0.0.0:135            0.0.0.0:0              LISTENING       1000\r\n\
  TCP    127.0.0.1:1776         127.0.0.1:50000        ESTABLISHED     2000\r\n\
  TCP    127.0.0.1:17760        0.0.0.0:0              LISTENING       3000\r\n\
  TCP    127.0.0.1:1776         0.0.0.0:0              ABHÖREN         4242\r\n\
  TCP    [::]:1776              [::]:0                 LISTENING       5151\r\n\
  TCP    [::1]:1776             [::]:0                 LISTENING       4242\r\n\
  TCP    [fe80::1%5]:1776       [::]:0                 LISTENING       6000\r\n\
  UDP    0.0.0.0:1776           *:*                                    7000\r\n";
        // The new board on 127.0.0.1 and an old dual-stack one on [::] are
        // both found (AMT-42); localized state, established connections,
        // :17760, a link-local bind, and UDP are not; PIDs are deduplicated.
        assert_eq!(netstat_listeners(out, 1776), vec![4242, 5151]);
        assert_eq!(netstat_listeners(out, 135), vec![1000]);
        assert!(netstat_listeners(out, 9999).is_empty());
        assert!(netstat_listeners("", 1776).is_empty());
    }

    #[test]
    fn tasklist_image_reads_the_first_csv_field() {
        assert_eq!(
            tasklist_image("\r\n\"bun.exe\",\"4242\",\"Console\",\"1\",\"50,000 K\"\r\n")
                .as_deref(),
            Some("bun.exe")
        );
        assert_eq!(
            tasklist_image("INFO: No tasks are running which match the specified criteria.\r\n"),
            None
        );
    }

    /// The parsers against the real tools, on CI's Windows runner: this test
    /// process listens on a port, and netstat + tasklist must name it.
    #[cfg(windows)]
    #[test]
    fn windows_tools_find_a_real_listener() {
        let me = std::process::id();
        let v4 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = v4.local_addr().unwrap().port();
        let out = tool_stdout("netstat", &["-ano"]).expect("netstat runs");
        assert_eq!(netstat_listeners(&out, port), vec![me]);
        // An IPv6 listener, like a pre-0.3.0 board's [::] bind (AMT-42).
        if let Ok(v6) = std::net::TcpListener::bind("[::]:0") {
            let port6 = v6.local_addr().unwrap().port();
            let out = tool_stdout("netstat", &["-ano"]).expect("netstat runs");
            assert_eq!(netstat_listeners(&out, port6), vec![me]);
        }
        let filter = format!("PID eq {}", std::process::id());
        let image = tool_stdout("tasklist", &["/FI", &filter, "/FO", "CSV", "/NH"])
            .and_then(|o| tasklist_image(&o))
            .expect("tasklist names this process");
        let me = std::env::current_exe().unwrap();
        assert!(image.eq_ignore_ascii_case(me.file_name().unwrap().to_str().unwrap()));
    }

    #[test]
    fn schtasks_args_are_idempotent_and_run_the_launcher() {
        let a = schtasks_create_args(Path::new(
            "C:\\Users\\a b\\AppData\\Local\\ametrite\\board.cmd",
        ))
        .unwrap();
        assert!(
            a.contains(&"/F".to_string()),
            "/F makes re-install idempotent"
        );
        assert!(a.contains(&"ONLOGON".to_string()));
        assert!(a.contains(&WINDOWS_TASK.to_string()));
        assert_eq!(
            a.last().unwrap(),
            "\"C:\\Users\\a b\\AppData\\Local\\ametrite\\board.cmd\"",
            "/TR is just the quoted launcher path"
        );
    }

    #[test]
    fn schtasks_args_refuse_a_tr_longer_than_schtasks_allows() {
        // 259 chars of path + 2 quotes = 261: the longest /TR schtasks takes.
        let fits = format!("C:\\{}.cmd", "x".repeat(259 - 7));
        assert!(schtasks_create_args(Path::new(&fits)).is_ok());
        let long = format!("C:\\{}.cmd", "x".repeat(260 - 7));
        let err = schtasks_create_args(Path::new(&long))
            .unwrap_err()
            .to_string();
        assert!(err.contains("too long"), "{err}");
        // schtasks counts UTF-16 units: an emoji is 1 char but 2 units.
        let emoji = format!("C:\\{}😀.cmd", "x".repeat(259 - 8));
        assert_eq!(emoji.chars().count(), 259);
        assert!(schtasks_create_args(Path::new(&emoji)).is_err());
    }

    #[test]
    fn reinstall_stops_the_old_board_and_the_new_port() {
        assert_eq!(ports_to_stop(Some(1776), || true, 1776), vec![1776]);
        assert_eq!(
            ports_to_stop(Some(5000), || unreachable!(), 1776),
            vec![5000, 1776]
        );
        // An install from before launchers recorded no port: its board most
        // likely ran on the default, whatever port is being installed now.
        assert_eq!(ports_to_stop(None, || true, 5000), vec![DEFAULT_PORT, 5000]);
        assert_eq!(
            ports_to_stop(None, || true, DEFAULT_PORT),
            vec![DEFAULT_PORT]
        );
        // A first install: a bun on the default port isn't ours to stop.
        assert_eq!(ports_to_stop(None, || false, 5000), vec![5000]);
    }

    #[cfg(windows)]
    #[test]
    fn windows_unit_is_the_launcher() {
        let u = unit_path().unwrap();
        assert!(u.ends_with(r"ametrite\board.cmd"), "{}", u.display());
    }

    #[test]
    fn windows_launcher_bakes_in_the_port_and_every_path() {
        let l = render_windows_launcher(
            Path::new("C:\\Users\\a\\.cargo\\bin\\amt.exe"),
            Path::new("C:\\Users\\a\\.bun\\bin\\bun.exe"),
            Path::new("C:\\Users\\a\\AppData\\Local\\ametrite\\web\\current\\server.ts"),
            Path::new("C:\\Users\\a\\AppData\\Local\\ametrite"),
            Path::new("C:\\Users\\a\\.local\\state\\ametrite\\web.log"),
            1777,
        );
        assert!(l.starts_with("@echo off\r\n"));
        assert!(l.ends_with("\r\n"), "cmd wants a terminated last line");
        assert!(
            !l.replace("\r\n", "").contains('\n'),
            "CRLF line endings only"
        );
        let lines: Vec<&str> = l.lines().collect();
        let at = |needle: &str| lines.iter().position(|x| x.starts_with(needle)).unwrap();
        // chcp before any path line, the port before bun starts.
        assert!(at("chcp 65001") < at("cd /d"));
        assert!(at("set \"AMT_PORT=1777\"") < at("\"C:\\Users\\a\\.bun"));
        assert!(l.contains("cd /d \"C:\\Users\\a\\AppData\\Local\\ametrite\" || exit /b 1\r\n"));
        assert!(at("setlocal DisableDelayedExpansion") < at("cd /d"));
        assert!(l.contains(
            "\"C:\\Users\\a\\.bun\\bin\\bun.exe\" run \"C:\\Users\\a\\AppData\\Local\\ametrite\\web\\current\\server.ts\" \
             >> \"C:\\Users\\a\\.local\\state\\ametrite\\web.log\" 2>&1\r\n"
        ));
        assert_eq!(launcher_port(&l), Some(1777));
        // The board finds amt through AMT_BIN, set before bun starts (AMT-55).
        assert!(l.contains("set \"AMT_BIN=C:\\Users\\a\\.cargo\\bin\\amt.exe\"\r\n"));
        assert!(at("set \"AMT_BIN=") < at("\"C:\\Users\\a\\.bun"));
    }

    #[test]
    fn windows_launcher_escapes_percent_and_keeps_other_characters() {
        let l = render_windows_launcher(
            Path::new("C:\\50%\\amt.exe"),
            Path::new("C:\\b&n %PATH%\\bun.exe"),
            Path::new("C:\\R&D (é)\\server.ts"),
            Path::new("C:\\R&D (é)"),
            Path::new("C:\\100%\\web.log"),
            1776,
        );
        // cmd expands %…% even inside quotes, so a literal % is doubled.
        assert!(l.contains("\"C:\\b&n %%PATH%%\\bun.exe\""), "{l}");
        assert!(l.contains("\"C:\\100%%\\web.log\""), "{l}");
        assert!(l.contains("set \"AMT_BIN=C:\\50%%\\amt.exe\""), "{l}");
        // & ( ) and non-ASCII are literal inside quotes; chcp 65001 covers é.
        assert!(l.contains("cd /d \"C:\\R&D (é)\" || exit /b 1"), "{l}");
        assert_eq!(launcher_port(&l), Some(1776));
    }

    #[test]
    fn windows_launcher_never_contains_a_verbatim_path() {
        // `canonicalize` returns `\\?\C:\...`; cmd rejects that as a current
        // directory ("CMD does not support UNC paths as current directories").
        let l = render_windows_launcher(
            Path::new(r"\\?\C:\Users\a\.cargo\bin\amt.exe"),
            Path::new(r"\\?\C:\Users\a\.bun\bin\bun.exe"),
            Path::new(r"\\?\C:\Users\a\repo\apps\web\server.ts"),
            Path::new(r"\\?\C:\Users\a\repo"),
            Path::new(r"\\?\UNC\srv\share\web.log"),
            1776,
        );
        assert!(!l.contains(r"\\?\"), "{l}");
        assert!(
            l.contains("cd /d \"C:\\Users\\a\\repo\" || exit /b 1"),
            "{l}"
        );
        assert!(l.contains(r"\\srv\share\web.log"), "{l}");
    }

    #[cfg(windows)]
    #[test]
    fn project_root_of_a_verbatim_app_path_is_plain() {
        assert_eq!(
            project_root(Path::new(r"\\?\C:\Users\a\repo\apps\web\server.ts")),
            PathBuf::from(r"C:\Users\a\repo")
        );
    }

    #[test]
    fn bun_is_found_on_path_then_bun_install_then_home() {
        let path_dir = tempfile::tempdir().unwrap();
        let install = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let on_path = path_dir.path().join("bun");
        let in_install = install.path().join("bin").join("bun");
        let in_home = home.path().join(".bun").join("bin").join("bun");
        for p in [&in_install, &in_home] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"").unwrap();
        }
        let path = std::env::join_paths([path_dir.path()]).unwrap();
        let find = |path: &std::ffi::OsStr, install: Option<&Path>, home: Option<&Path>| {
            find_bun_in(Some(path), false, None, install, home)
        };
        // Everything present: PATH wins.
        std::fs::write(&on_path, b"").unwrap();
        assert_eq!(
            find(&path, Some(install.path()), Some(home.path())).unwrap(),
            on_path
        );
        // Not on PATH: $BUN_INSTALL/bin beats ~/.bun/bin.
        std::fs::remove_file(&on_path).unwrap();
        assert_eq!(
            find(&path, Some(install.path()), Some(home.path())).unwrap(),
            in_install
        );
        // No BUN_INSTALL (or it has no bun): fall back to ~/.bun/bin.
        assert_eq!(find(&path, None, Some(home.path())).unwrap(), in_home);
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            find(&path, Some(empty.path()), Some(home.path())).unwrap(),
            in_home
        );
        // No PATH at all still reaches the probes.
        assert_eq!(
            find_bun_in(None, false, None, None, Some(home.path())).unwrap(),
            in_home
        );
    }

    #[test]
    fn bun_probe_uses_exe_names_on_windows() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".bun").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("bun.exe"), b"").unwrap();
        assert_eq!(
            find_bun_in(None, true, Some(".COM;.EXE"), None, Some(home.path())).unwrap(),
            bin.join("bun.exe")
        );
    }

    #[test]
    fn missing_bun_error_lists_every_location_searched() {
        let home = tempfile::tempdir().unwrap();
        let install = tempfile::tempdir().unwrap();
        let err = find_bun_in(
            Some(std::ffi::OsStr::new("")),
            false,
            None,
            Some(install.path()),
            Some(home.path()),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("PATH"), "{err}");
        assert!(err.contains("$BUN_INSTALL/bin"), "{err}");
        assert!(err.contains(&install.path().join("bin").display().to_string()));
        assert!(err.contains("~/.bun/bin"), "{err}");
        assert!(err.contains(&home.path().join(".bun").join("bin").display().to_string()));
        assert!(err.contains("--bun"), "{err}");
        // Unset inputs are named too, so the user knows they were considered.
        let err = find_bun_in(None, false, None, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("BUN_INSTALL is not set"), "{err}");
    }

    #[test]
    fn launcher_port_reads_only_a_well_formed_setting() {
        assert_eq!(launcher_port("set \"AMT_PORT=8080\"\r\n"), Some(8080));
        assert_eq!(launcher_port("  set \"AMT_PORT=8080\"  "), Some(8080));
        assert_eq!(launcher_port("set \"AMT_PORT=99999\""), None, "not a u16");
        assert_eq!(launcher_port("set \"AMT_PORT=\""), None);
        assert_eq!(
            launcher_port("set \"AMT_PORT=0\""),
            None,
            "never a real port"
        );
        assert_eq!(launcher_port("rem set \"AMT_PORT=1\""), None);
        assert_eq!(launcher_port("@echo off\r\n"), None);
    }

    #[test]
    fn embedded_app_mirrors_the_real_apps_web_tree() {
        // NOT a hardcoded list: walk the actual apps/web directory so adding a
        // new source file without embedding it fails THIS test instead of
        // shipping released binaries whose board 500s on a missing import.
        let web_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps/web");
        let mut expected: Vec<(String, String)> = Vec::new();
        let mut walk = vec![web_root.clone()];
        while let Some(dir) = walk.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    if path.file_name().is_some_and(|n| n == "node_modules") {
                        continue;
                    }
                    walk.push(path);
                    continue;
                }
                let rel = path
                    .strip_prefix(&web_root)
                    .unwrap()
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                // Tests and lockfiles aren't needed to serve (the app has zero
                // npm deps; verified against a live bare-copy serve).
                if rel.ends_with(".test.ts") || rel == "bun.lock" {
                    continue;
                }
                expected.push((rel, std::fs::read_to_string(&path).unwrap()));
            }
        }
        assert!(!expected.is_empty(), "walk found nothing — wrong root?");
        for (rel, content) in &expected {
            let embedded = EMBEDDED_WEB_APP
                .iter()
                .find(|(n, _)| n == rel)
                .unwrap_or_else(|| panic!("{rel} exists in apps/web but is NOT embedded"));
            assert_eq!(embedded.1, content, "{rel} embedded stale vs the tree");
        }
        for (name, _) in EMBEDDED_WEB_APP {
            assert!(
                expected.iter().any(|(rel, _)| rel == name),
                "{name} is embedded but no longer exists in apps/web"
            );
        }

        // And extraction reproduces the set verbatim.
        let dir = tempfile::TempDir::new().unwrap();
        let server = extract_embedded_web_app(dir.path()).unwrap();
        assert_eq!(server, dir.path().join("server.ts"));
        for (name, content) in EMBEDDED_WEB_APP {
            let on_disk = std::fs::read_to_string(dir.path().join(name)).unwrap();
            assert_eq!(&on_disk, content, "{name} extracted differently");
        }
    }

    #[test]
    fn resolution_order_is_flag_env_checkout_embedded() {
        let data = tempfile::TempDir::new().unwrap();
        let no_checkout = tempfile::TempDir::new().unwrap();

        // 1. Explicit flag wins over everything.
        let flag = Path::new("/explicit/server.ts");
        assert_eq!(
            resolve_app(
                Some(flag),
                Some("/env/server.ts".into()),
                no_checkout.path(),
                data.path()
            )
            .unwrap(),
            flag
        );
        // 2. Env beats discovery — and is returned verbatim even when bad, so
        //    a typo errors loudly downstream instead of silently falling back.
        assert_eq!(
            resolve_app(
                None,
                Some("/env/server.ts".into()),
                no_checkout.path(),
                data.path()
            )
            .unwrap(),
            Path::new("/env/server.ts")
        );
        // 3. A checkout above cwd wins over the embedded copy.
        let repo = tempfile::TempDir::new().unwrap();
        let app_dir = repo.path().join("apps").join("web");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(app_dir.join("server.ts"), "// local").unwrap();
        let deep = repo.path().join("crates").join("x");
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(
            resolve_app(None, None, &deep, data.path()).unwrap(),
            app_dir.join("server.ts")
        );
        // 4. Nothing anywhere: the embedded copy is extracted and used — the
        //    packaged-install path.
        let resolved = resolve_app(None, None, no_checkout.path(), data.path()).unwrap();
        assert_eq!(resolved, data.path().join("server.ts"));
        assert!(resolved.is_file(), "fallback must actually extract");
    }

    #[test]
    fn re_extract_leaves_identical_files_untouched() {
        // The service manager restarts `serve` after a crash; rewriting
        // unchanged sources would spin bun's file watcher in a reload loop.
        let dir = tempfile::TempDir::new().unwrap();
        extract_embedded_web_app(dir.path()).unwrap();
        let before = std::fs::metadata(dir.path().join("server.ts"))
            .unwrap()
            .modified()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        extract_embedded_web_app(dir.path()).unwrap();
        let after = std::fs::metadata(dir.path().join("server.ts"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(before, after, "identical content must not be rewritten");

        // A tampered file is healed back to the embedded content.
        std::fs::write(dir.path().join("server.ts"), "corrupted").unwrap();
        extract_embedded_web_app(dir.path()).unwrap();
        let healed = std::fs::read_to_string(dir.path().join("server.ts")).unwrap();
        assert!(healed.len() > 100, "extraction heals a tampered copy");
    }

    #[test]
    fn web_data_dir_is_stable_and_outside_protected_folders() {
        let d = web_data_dir().unwrap();
        // Stable on purpose: service units bake this path into ExecStart, so a
        // versioned dir would strand every installed service on upgrade.
        assert!(
            d.ends_with(PathBuf::from("ametrite").join("web").join("current")),
            "unit paths must survive upgrades: {}",
            d.display()
        );
        // The whole point of the data dir on macOS: no TCC-protected segment,
        // so the login service can read the app without a grant.
        for guarded in ["Documents", "Desktop", "Downloads"] {
            assert!(
                !d.components().any(|c| c.as_os_str() == guarded),
                "{} sits in a protected folder",
                d.display()
            );
        }
    }

    #[test]
    fn find_web_app_walks_up_from_a_subdirectory() {
        let root = tempfile::TempDir::new().unwrap();
        let app = root.path().join("apps").join("web");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("server.ts"), "//").unwrap();
        let deep = root.path().join("crates").join("amt").join("src");
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(
            find_web_app(&deep),
            Some(app.join("server.ts")),
            "serve works from anywhere inside a checkout"
        );
        let outside = tempfile::TempDir::new().unwrap();
        assert_eq!(find_web_app(outside.path()), None);
    }
}
